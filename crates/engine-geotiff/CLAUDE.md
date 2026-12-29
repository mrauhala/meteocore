# engine-geotiff crate — Claude Instructions

GeoTIFF/COG data engine. Read the root `CLAUDE.md` first — Critical Rules 5
(no per-pixel projection; `src/resample.rs` is the workspace reference
implementation) and 6–7 (poll on background runtime; ds-storage bridge)
apply here.

## Format & sources

- **Must be tiled COG.** Strip-based TIFFs are rejected. One parameter
  (band) per collection.
- **`band` against the files (#34):** `do_scan` drops a scanned file without
  the configured band with a WARN, from the header the scan reads anyway. A
  first scan that keeps nothing for that reason is a load error; an empty
  source is not. A STAC item is listed before its header is read, never at
  boot, so its asset gets the WARN when its header loads
  (`install_stac_metadata`) and reads as nodata. `TiffMetadata::has_band`
  guards every read: an index past the pixel's samples is the next pixel's.
  Pinned in `band_tests`.
- **Where a band is (`PlanarConfiguration`):** interleaved by pixel, or
  each band's tiles in a plane of its own (`TiffMetadata::planar`, per level
  in `OverviewLevel::planar`). Take a chunk's index from
  `TiffMetadata::band_chunk` and its samples from `chunk_layout` /
  `chunk_samples`, never `safe_tile_index` and `samples_per_pixel`; the
  pre-warm plans from the same `plane_start`. The range-read decoder swaps
  big-endian samples, then undoes predictor 2 per band on whole samples, as
  libtiff does. `band_tests` reads every layout of `tests/fixtures/bands/`
  locally and by range.
- **Window copies go row by row** (`reader::for_each_tile_row`, #210): one
  bounds check a row, clipped edge chunks included, never one a pixel.
- **CRS:** WGS84, TM, LAEA, LCC, Stereographic (math in
  `ds-core/src/geo.rs`). Earth model: `reader::stated_figure` (#1243),
  libgeotiff's order: semi-major axis (2057) with semi-minor (2058) or
  inverse flattening (2059, 0 = sphere), which GDAL writes for every
  figure, else the `GeogEllipsoidGeoKey` (2056) EPSG code via
  `EPSG_ELLIPSOIDS` (every metre-based EPSG ellipsoid in proj.db). TM/LAEA
  take it as `figure`; LCC only a sphere (`radius`, #810) or WGS84/GRS80,
  any other ellipsoid is a load error, as in `ds_core::cf`. No stated
  figure ⇒ WGS84, EPSG:3067/3035 by code too. An unknown 2056 code or
  invalid axes is a load error, never a WGS84 guess. `crs_label` claims
  those codes only on a WGS84-like figure (`Ellipsoid::is_wgs84_like`).
  Fixtures: `tm_airy.tif` (GDAL axis keys), `laea_bessel_code.tif` (code
  only, crafted with `listgeo` + `geotifcp -g`). Extent and footprint guard:
  `bbox_with_poles` / `footprint_envelope`, never `bbox()`; a full-turn
  footprint bounds latitude only (`map_read::footprint_window`). LCC 2SP
  takes its origin from the false-origin GeoKeys (3084-3087), the
  natural-origin ones (3080-3083) only as a fallback.
- **Raster type:** `GeoTransform`'s origin is a corner, so a file whose
  `GTRasterTypeGeoKey` (1025) is 2, RasterPixelIsPoint, has half a pixel
  taken off its tiepoint or matrix origin (`reader::is_pixel_is_point`).
- **Reprojection:** `bbox_to_pixels()` samples 20 points per edge to capture
  projection curvature.
- **Data sources (mutually exclusive):** local directory (`data_path`), S3
  (`endpoint` + `bucket` + `prefix_pattern`), or STAC (`stac_url` +
  `stac_asset_allowlist`).
- **STAC security:** `stac_asset_allowlist` is mandatory (SSRF protection).
  Each entry's path must end in `/` (a bare host's is `/`), else a load
  error: `https://host/data` would admit `https://host/data-staging/` (#1613).
  HTTP redirects disabled. Pagination origin-checked.
- **Filename → timestamp:** the shared `ds_storage::discovery::FilenameMatcher`
  (#817), built once by `resolve_filename_config` (none in STAC mode) and
  shared with engine-odim — never re-implement it here. A
  `filename_template` is anchored `^…$`, so `.tmp`/`.part` partial uploads
  never match even with `exclude_patterns` emptied; an explicit
  `filename_pattern` is used as written and logged at WARN when unanchored.
- **Catalog scan:** `catalog::scan_directory` and `catalog::scan_remote` list
  and match through the shared `ds_storage::discovery::{scan_local,
  scan_remote}` (#817), which sorts, keeps one file per timestamp (greatest
  path or key wins, logged) and caps. A dynamic prefix pattern's prefixes are
  listed concurrently, at most `MAX_CONCURRENT_LISTS` at a time, never one
  `list` per prefix in a loop (root Critical Rule 9). `exclude_patterns` go
  into the scan as `ScanSpec.exclude`, for local and remote sources, and drop
  a basename before it is matched. Never filter them after the scan: an
  unanchored `filename_pattern` matches `….tif.part`, which sorts after its
  finished `….tif` and would win the timestamp before being dropped (#817
  review). The scan also skips hidden names (`.name`) whatever
  `exclude_patterns` holds (#1009), and the remote scan skips objects in a
  hidden folder below the prefix, such as rsync `--delay-updates`'
  `.~tmp~/` (#1029); the local scan never descends into a folder. The
  engine keeps its post-processing:
  the pending-file readiness check and metadata reuse (local), header reads
  (remote). A remote entry is reused only for a listing that names its
  version (`FileEntry::lists_as`: the size, then the ETag, else
  `Last-Modified`, #1055), so an object overwritten in place is read again.
  The readiness check is the shared
  `ds_storage::discovery::PendingFile` over the file's size
  (`ObjectVersion::sized`, #1067): a file that appears between polls is
  catalogued once two more polls see its size unchanged, and the initial
  scan accepts every file at once. The local scan skips symlinks, because
  metadata reuse compares the directory entry's own size, mtime and inode.
  A dynamic source passes no `max_files` to the scan: `do_scan` trims after
  the metadata pass, so a file that fails to parse does not cost a slot.
- **Remote header read (#1003):** a header read that fails (its
  `get_range_many` slot is `Err`) is not a header that does not parse
  (`TiffMetadata::from_header_bytes` is `None`). Only the second, and a
  source that ignores `Range` (`range_not_honoured`), take the
  full-download fallback. On a failed read the scan leaves the file out of
  the catalog, so the next poll reads its header again. A timeout is not a
  non-COG, and a full download from the same stalled storage only stalls
  longer. `from_header_read` is the one-object form, for tests. The STAC
  loader's direct-HTTP header read (`from_http_header_read`, #1025) makes
  the same split as `HttpHeaderRead`: `NotCog` and `RangeIgnored` (a 200)
  download whole; `Err` (no answer, a 5xx or 429, a body cut short) or a
  401/403 fails that load with the tile reads' 503 (`failed_asset_read`:
  `Unavailable` for a 429, 502, 503 or 504, else `ResourceExhausted`), and
  the next request loads again. So does a HEAD
  (`StacClient::head_asset_async`) without answer or with a 429 or a 5xx
  other than 501; its other non-404 statuses, such as a GET-only signed
  URL's 403, still mean an unknown size and a full download, whose 429,
  502, 503 or 504 is `Unavailable` too. That download
  (`StacClient::get_asset_async`) reads at most `MAX_REMOTE_FILE_SIZE`
  bytes whatever the item's `file:size` or the HEAD stated: an answer
  whose `Content-Length` states more is refused before its body, else the
  body once the bytes read pass the cap. The collection document and every
  `/items` page read at most `STAC_MAX_PAGE_BYTES` (16 MiB), a longer one
  an invalid answer. All of them, and range reads, go through
  `reader::read_body_within`, the one capped body reader.
- **Remote metadata pass (#1042):** `catalog::load_remote` reads new files'
  headers newest first through `DataStore::get_range_many`,
  `SCAN_READ_CONCURRENCY` (4) in flight, in batches of `SCAN_READ_BATCH`
  (32, so a backlog holds at most 16 MiB of headers at once), then
  downloads the fallbacks through `get_many_with_budget`, newest first,
  four at a time. Never loop one blocking read per file (root Critical
  Rule 9). The per-scan read budget (`scan_remote_within`, 120 s) is the
  batch's `until`: a header read not finished by then is dropped, nothing
  starts after it, and the files left over, the oldest, wait for the next
  poll. A group of downloads that started runs to its end. Engine
  construction's initial scan is the same pass.
- **A failed prefix keeps its frames (#1613):** on a dated `prefix_pattern`
  source a prefix whose LIST fails, one over ds-storage's listing ceiling
  included, keeps the entries the replaced catalog has below it inside the
  window (`Catalog::keep_unlisted`), before the `max_files` trim. The poll
  still counts as failed.
- **Poll back-off (#1584):** only a failed poll backs `poll_loop` off
  (`poll_delay`: 2×, 4×, 8×, then `MAX_POLL_BACKOFF`, 16× the interval):
  a scan that errs, or one that catalogued nothing where the catalog held
  files because a LIST or a metadata read failed (`PollScan::faulted`,
  from `RemoteCatalogScan`'s failed prefixes and `unread` files). A
  listing with no file in it keeps the catalog and the interval, so a
  source that publishes late is caught up with on the next poll; never
  count it as a failure. Its WARN is logged on the polls a backed-off run
  makes (`empty_poll_line`), an ERROR from the 10th line, as before.
  A partial failure that still catalogues files is a success, as before.

## STAC metadata loading (#90, #889, #1075)

- Construction reads only the collection extent. `poll_loop` runs the first
  `poll_cycle` before its first sleep (#1409), on the poll runtime with
  nothing waiting on it, so a restart or a reload's rebuilt engine has
  timesteps without a poll interval passing. Other sources scan at
  construction instead. An empty previous catalog makes everything in that
  first listing fresh, so it costs the most any poll of the collection does:
  the collection GET, the last hour's `/items` pages, up to
  `STAC_PRELOAD_MAX_ITEMS` headers and `PREWARM_MAX_FRAMES` warmed frames,
  each within the limits below. No stagger: the remote sources' construction
  scans and startup pre-warm have none either. A failed first poll is any
  failed poll: a WARN, the catalog kept, the next one after the 2× backoff.
  An engine shut down during its listing starts no preload or pre-warm.
- Each `poll_cycle` adds items newer than the newest entry as stubs (the
  first poll: the last hour), then `preload_stac_metadata` fetches the
  header/IFD of the ones it just discovered or found holding another item
  (`Catalog::fresh_since`, #1055), on the poll runtime: newest
  `STAC_PRELOAD_MAX_ITEMS` only, `STAC_PRELOAD_CONCURRENCY` in flight, async
  reqwest end to end. Never loop the sync `load_stac_entry_metadata` there:
  that is N sequential blocking round trips (root Critical Rule 9).
- `RasterInfo`'s `native_crs`, `grid_size` and `native_grid` come from a
  loaded entry (#322); `build_raster_info` stays a pure read, never a
  fetch. A poll whose catalog then holds no live loaded entry loads one
  more within the preload budget (`preload_stac_grid`): the newest stub
  its preload did not try, one per poll. That covers a preload whose reads
  all failed or found the assets gone, and the next poll that lists nothing
  new. A catalog without a loaded entry, such as a `max_files` trim to new
  stubs, keeps the last snapshot's grid. So `CRS:84` is only the
  placeholder before the first entry loads: an engine before its first
  poll, a reload's rebuilt one included.
- The request path is the fallback for older items (on-demand listings:
  `list_stac_window` for EDR, `merge_range_listing` for a render), items
  past the cap and failed preloads. A render
  loads its one item (`ensure_metadata`). An EDR query loads every stub in
  its window through `load_cold_stac_entries` (#889); a query without
  `datetime`, every stub in the catalog. More than
  `STAC_REQUEST_MAX_COLD_ITEMS` (400; a closed one-day window of
  five-minute frames is 289 items) is a 400 `QueryTooLarge` naming both
  counts and telling the client to narrow, or add, a datetime window.
  `ensure_entries_loaded` counts an on-demand STAC response before it
  installs it, so a refused query leaves no stubs behind to count against
  later queries. The stubs a query without `datetime` can still meet are a
  poll backlog past the preload cap and items whose load failed; a windowed
  query loads those in its window.
- The on-demand listing (`list_stac_window`, through
  `StacClient::list_within`) counts the window's cold items page by
  page and stops paging once they pass `STAC_REQUEST_MAX_COLD_ITEMS`
  (#1075). Later pages only add items, so the 400 gives the count so far as
  "at least N" and installs nothing; a listing that reaches its last page
  gives the exact count. A catalog with `max_files` lists the window in
  full: its trim can drop window items again, and the count after the trim
  decides, as before.
- A listing `STAC_MAX_PAGES` (1000) or `STAC_TOTAL_TIMEOUT` (600 s) ends with
  a page left is `StacListing::Cut`, never `Complete` (#1400). A window counts
  as listed once it holds an item: the catalog keeps no record of what was
  listed, so a request path installs nothing from a cut listing. Merging the
  items read so far would keep the rest out for good, and a `max_files` trim
  would keep the newest of what was read, not of the window. An EDR query is
  the 400 `QueryTooLarge`, as a listing stopped past the cap is, and no
  failure of the STAC API. A render lists only over an empty catalog
  (`merge_range_listing`): 503 `Unavailable`, counted by the circuit breaker,
  and the first poll to install an item ends those listings. A poll keeps
  what it read (`fetch_items`), since its next listing starts after the newest
  item. On a host that lists newest first the older part of that listing is
  then never read; a poll's window starts at its newest entry, so it takes
  over 100 k new items or 600 s to get there.
- **Listings of one window (#1418, `src/listings.rs`):** an EDR query holds
  one of api-edr's query slots, shared by every collection, while it lists.
  So `list_stac_window` stops at the request's deadline, dropping the page in
  flight, and `WindowListings` keeps its progress: the next query over the
  window goes on from that page, and the page and time caps count over all of
  a listing's requests. Never cut a query's listing at the deadline without
  keeping its progress: each retry would list from the first page again and
  never get past it. A kept link the host refuses starts the listing over.
  Progress and cuts are kept 5 minutes (`REMEMBER`), in bounded numbers.
  - A cut window, and any window holding it, is the same 400 without a
    listing until then; one listing then tries again. A rolling or shifted
    window is another window: each lists for itself, up to its deadline.
  - Queries over the same window wait for its one listing, in
    `block_in_place` and no longer than their own deadline.
  - `window_to_list` lists nothing for a window older than all a full
    `max_files` catalog keeps (`Catalog::trims_all_until`): the trim would
    drop every item, so the answer is no data either way. Live entries
    count, since a gone one frees its slot.
  - A render's listing (`fetch_items_until`) still runs past its deadline:
    it lists only over an empty catalog, and the first poll to install an
    item ends those listings.
- **Circuit breaker** (`STAC_CIRCUIT_BREAKER_THRESHOLD`): it guards the
  request paths' on-demand listings and counts only those. It is checked
  right before each listing, never on entry: a render or EDR query the
  catalog answers is served while it is open, loaded frames and stubs
  alike. It counts the STAC API's failures: a 5xx or transport error
  through the retries, a 408 or 429, a render's cut listing, and a query's
  listing whose deadline came with no page answered in 10 s or more
  (`HostAnswer::Stalled`, #1418): the deadline comes before the page's own
  timeouts, so nothing else would count a host that hangs. A page the
  host refused with another 4xx is `StacListing::Refused` and counts
  nothing: a client shapes the window, so a refusal says nothing of the
  host's health.
- A window end RFC 3339 cannot write, outside years 0000 to 9999, is listed
  open (`..`) on its open side and clamped on the other
  (`stac::datetime_param`). EDR parses an open `..` end into
  `MIN_UTC`/`MAX_UTC`; written out, those were dates the host refused.
- An area query checks its window's grid between that count and the loads
  (`check_window`, #1075): the bbox must meet the grid, then the mask,
  response and native-window budgets, `area::AreaGrid::plan` as
  `query_grid` runs it (see EDR below). The answer uses the grid of
  the window's first entry, so that is the grid checked. Loaded, it is
  checked at once and a refused query loads nothing. A stub loads alone
  first, one round trip, so a refused query loads that one item, not the
  window. The loaded entry nearest it only decides whether that extra
  round trip is needed: its grid passing the check lets the first entry
  load with the rest. Entries can differ in grid, so never refuse on that
  estimate. The checks after the loads stay, for scanned sources and for a
  catalog that changed meanwhile.
- The cold items load `STAC_PRELOAD_CONCURRENCY` at a time under one
  `block_on` of the STAC bridge, and none starts once the request's
  `ds_core::deadline` has passed. Never loop `ensure_metadata` over a
  window's cold items: that is N sequential round trips on the request
  worker. Its one loop is the wait afterwards for the items another loader
  held, bounded by that loader's claims.
- Every loader shares `fetch_stac_entry_metadata`, `settle_stac_load`
  (install, or drop a gone asset, #1119) and the `loading_in_flight`
  single-flight set. The preload and a query's concurrent loads claim
  through `claim_and_load_stac_entry`, which `try_claim`s without parking: a
  future parked on the condvar would stall every other load of its
  `block_on`. The preload skips an item someone else is loading. A query
  waits for such items (`ensure_metadata`) only after its own loads finish,
  holding no claim, so two loaders never wait on each other; it loads an
  item itself only when that loader gave it up. Install through
  `install_stac_metadata`, whose `rcu` keeps concurrent loaders from
  dropping each other's update. A poll keeps a load that finished during its
  scan only for the same object (`Catalog::keep_loads_from`: href and
  `file:size`); a stub of another item at that timestep stays a stub and
  loads afresh (#1055).
- **Request deadlines (#18):** a wait on another loader's claim
  (`InFlightLoads::wait_then_claim`, from `ensure_metadata`) ends at the
  request's `ds_core::deadline` with `DeadlineExceeded` and no claim, so
  that load goes on and installs for the retry; without a deadline it waits
  up to `CONCURRENT_LOAD_WAIT` as before. A render's deadline (3 s by
  default) is shorter than that 10 s, so a render never takes over a stuck
  load: its frame is a 503 until the loader's own HTTP timeouts (30 s per
  request) end the load; an EDR query's 30 s still takes over at 10 s. Past the
  deadline nothing new starts: no load is claimed and no on-demand listing
  begins (`StacClient::list_within`), which counts no circuit-breaker
  failure. What started runs to its end within its own limits and installs
  for the retry: a claimed load (the metadata fetch has no deadline), a
  query's cold loads in flight, which one failing does not drop, and a
  render's listing. A query's listing stops there and keeps its progress
  (#1418, above). The client has its 504
  or 503 from the executor at the deadline; this only holds the worker. EDR
  position and area check the deadline before each file and a render before
  it decodes: a local read checks none of its own.

## Decode admission

`[memory.caches] geotiff_decode` (default 1024; 0 rejects cold decodes) bounds
transient local/remote GeoTIFF decoding across collections and APIs.
Decoded-chunk cache hits reserve no tile; cache retention has its own budget. Local
misses reserve native output plus the decoder’s capped 64 MiB intermediate
buffer. Remote reservations include the encoded input, bounded raw output and
the one-band native tile, and stay owned until parallel tile assembly releases
them. A map's source windows (`f64` with NaN for nodata, 8 B a
pixel, or the u8 path's bytes) are reserved by `reader::reserve_map_windows`
before the first tile is read, but only the pixels past 16 a pixel of output
(#1614). What the output bounds must stay uncharged: a view on the overview
made for it reads 1 to 4 source pixels an output pixel, about 9 in square
degrees at 68°N, and charged, 24 warm 2560 × 1440 renders side by side
filled the default budget and were refused. Pinned by
`only_source_windows_the_output_does_not_bound_are_reserved`. An EDR area's
window is bounded by `MAX_AREA_VALUES`, not reserved.
Exhaustion propagates as HTTP 503, never
as transparent pixels or an error image. This is separate from render output
admission and does not cover other engines.
A full-resolution map window has its own source-pixel cap,
`reader::MAX_MAP_PIXELS`; the root CLAUDE.md "Pixel budgets" lists each
budget and its client-visible failure. `decode_budget` owns the static and
env var; the accounting is `ds_executor::budget::ByteBudget`, shared with
engine-zarr.

## Caches

- **Tile cache:** compressed bytes in an LRU (default 256 MB), **remote
  sources only** — local files read compressed bytes cheaply from the page
  cache. Keyed by object path, layout generation, IFD and chunk: the
  generation (`RemoteTileInfo::generation`) is unique per header read, so an
  object republished under its path and read again never meets the tiles of
  the bytes it replaced (#1055).
  A local source builds it with capacity 0 (#1318). Built with hot
  allocation 0.5 (`cache::HOT_ALLOCATION`, as #992): the pre-warm fills it
  ahead of reads, and under quick_cache's 0.97 a full cache evicts a
  pre-warmed frame first. `APPROX_TILE_BYTES` (32 KiB) sets the shard
  floor: a tile under 512 KiB is admitted at any power-of-two
  `tile_cache_mb` whatever the CPU count. Re-check
  `a_tile_under_half_a_mebibyte_is_admitted_at_every_size` before lowering
  either.
  Marked `prewarmed()` (#1308): its eviction and ghost-hit numbers undervalue
  pre-warmed tiles.
  A reload changing only `tile_cache_mb` resizes it in place
  (`GeoTiffEngine::apply_cache_sizes`, #1311) while its shards, kept from
  its build, suit the new size (`ds_cache::ByteBoundedCache::resizes_in_place_to`):
  a shrink to fewer shards' worth would give slices that refuse 512 KiB
  tiles, a growth past four times its shards has little to keep, and a
  growth from 0 would lose `HOT_ALLOCATION`. Those rebuild the engine.
- **Rendered image cache** (default 256 MB, `[server] rendered_cache_mb`) shared
  across WMS/Maps/Tiles; see `crates/api-wms/CLAUDE.md`.
- **Decoded-chunk cache (#463, #468):** process-global byte-bounded LRU of
  *decoded* native source tiles for local files **and** remote COGs
  (`[memory.caches] geotiff_decoded_chunk`, default 512, 0 disables; one shared
  budget). The WMS meta-tile loop renders one viewport as ~50–190
  independent `get_raster_tile` calls whose covering source tiles overlap;
  without the memo each source tile is LZW/DEFLATE-decoded 4–8× per frame.
  Local keys are `(path, mtime, size, inode, ifd, chunk)` — inode included
  because mtime+size alone miss a same-size same-second atomic rename
  (#253) — so a replacement can't serve stale pixels. Remote keys are
  `(path, SourceTileCache namespace, layout generation, band, ifd, chunk)`: the
  generation as in the compressed cache, per engine, one band only (a
  2-band OPERA Float32 tile is 1 MB). Remote reads are deliberately NOT single-flight: a fill includes
  the range fetch, and a fetch-pool worker must not wait on another
  request's I/O. Nodata + scale/offset (and a local chunk's band
  extraction) are applied at copy time for the intersecting window only.
  Warm OPERA full-viewport renders fell from 124–235 ms to 53–82 ms
  (`docs/performance/geotiff-remote-decode.md`).
- Remote bbox reads can coalesce nearby compressed cache misses with
  `MC_COG_RANGE_BATCH_TILES` (default **1: disabled**, clamped 1–16). An
  opt-in batch is capped at 1 MiB, 4 KiB per gap and 10% total overfetch.
  Its input is charged to decode admission alongside each decoded tile.
  Cache entries own individual tile allocations: never insert `Bytes::slice`
  of a batch into the LRU, because its weigher would undercount retained RAM.
  Both object-store and direct HTTP use the same planner. Short/rejected
  batches fall back to individual reads; admission/deadline errors fail the
  request. Keep it opt-in until measured on the deployment: current OPERA
  tests reduce request count but do not establish a latency win. See
  `docs/performance/cog-range-batching.md`.
- Remote tile fetch concurrency: `MC_COG_TILE_CONCURRENCY` (default 16,
  clamp [1,1024]). It's I/O-bound — size by RTT, not cores. It bounds the
  fetches of all concurrent renders together. A projected (meta-tiled) WMS
  render asks for only the new source tiles of one meta-tile at a time, so
  a larger pool does not shorten its first view; a whole-viewport
  `get_raster_tile` (WMS EPSG:4326, Maps) fetches every missing tile at once
  and does wait on the pool. Raise it (32–64) when cold renders queue on a
  high-RTT store.
- **First-view pre-warm (#1004, `src/prewarm.rs`):** the WMS meta-tile loop
  is sequential, so a cold remote frame pays one storage round trip for
  every meta-tile that reaches a source tile no earlier one fetched
  (`docs/performance/cog-first-frame.md`). `prewarm_new_frames` therefore
  reads the encoded tiles of the frames a poll discovers (object store and
  STAC) into the compressed tile cache: the newest `PREWARM_MAX_FRAMES`
  absent from the previous catalog or holding another object there
  (`Catalog::fresh_since`, #1055), levels coarsest first while the frame
  stays within `prewarm::frame_cap` (`MC_COG_PREWARM_MB`, default 32 MiB,
  0 off, at most 1/8 of the tile cache's capacity, raised to its
  published keep floor up to 1/4 of the capacity, so a cache tier 2
  shrank still warms the frame its keep protects and a cache shrunk
  under pressure does not give one frame half its capacity), coalesced
  by `range_batch::plan`,
  4 reads in flight on the poll runtime's blocking pool through the
  explicit-handle bridges, within `PREWARM_BUDGET`. `poll_loop` warms the
  startup catalog before its first sleep; on a STAC source its first poll
  does that. It fills the compressed cache
  only: a decoded OPERA frame is ~100 MB of the shared decoded-chunk
  cache. Each read holds `decode_budget::BUDGET.try_reserve_background`,
  which leaves half the budget to requests and is not a counted rejection.
  While requests hold more, a read waits up to `prewarm::BUSY_WAIT` (2 s)
  and is then left to them: never skip at the first refusal, or a render
  burst at poll time leaves the new frame cold. It logs `Pre-warmed N new
  frame(s) for first views: …` per poll, and a WARN for reads that failed,
  were cut off by `PREWARM_BUDGET` or gave up on a busy budget.
  Requests take the tile cache through `request_tile_cache`, which stamps
  `prewarm::LastRead`; never pass `&self.tile_cache` on a request path, or
  that read does not count (#1318). An engine starts as if read, so a
  restart pre-warms as before. A collection not read within
  `prewarm::read_window` (max(2 × poll, 30 min)) warms only
  `select_timestamp(None)`'s frame when it is fresh, and
  `SourceTileCache::keep_only` drops every other object's tiles, because an LRU
  never shrinks on its own. The switch logs once at INFO.
- A render cut off by its deadline keeps every tile it already fetched:
  each tile is cached as it lands and only in-flight reads are dropped, so
  the client's retry fetches the rest
  (`a_deadline_cut_read_keeps_fetched_tiles_for_the_retry`).

## Keep floor (#1314)

- A remote collection publishes its tile cache's keep floor beside its
  demand, in `refresh_raster_info` under `demand_lock`, only when it
  changes: `prewarm::frame_keep` over the newest frame's loaded header,
  the levels `plan_frame` takes within `frame_cap` of the cache's
  configured size (`SourceTileCache::configured`, set at build and by
  `apply_cache_sizes`, never the capacity elastic memory moved; one home,
  `levels_within`), each tile weighed as the cache weighs it
  (`cache::tile_weight`), at most `KEEP_MAX_BYTES` (32 MiB); after a day
  without a lookup, its coarsest level (`when_quiet`). None for a local
  collection, before the newest header loads, or with the pre-warm off.
  `the_keep_floor_is_the_newest_frames_prewarmed_tiles` pins it against
  what the cache holds after a pre-warm;
  `a_cache_tier_2_shrank_still_prewarms_the_frame_its_keep_protects` the
  keep and the cap on a cache below eight keeps.

## Remote tile read failures (#1051, #1074)

`reader::read_remote_chunk_with_retry` is the one policy for every remote
tile read: map renders (WMS, Maps, Tiles), EDR area and radius
(`read_bbox`) and EDR position (`read_pixel`). `read_encoded_chunk` gives a
failure a class, `TileReadError`, and the class decides, never the message:

- **`Fetch`**: a storage or transport error, or a short body. Retried twice
  (50 ms, then 100 ms, within the request deadline). Still failing, the
  read fails (#1523). A store whose last answer was a 429, 502, 503 or 504
  stays `Unavailable` (#1355): `range_read_error` adds context through
  `with_storage_context`, and a STAC asset's status is typed by
  `reader::http_status_error` over `ds_storage::is_unavailable_status`.
  Every API answers it 503 `SourceUnavailable` with `Retry-After: 10` and
  logs the detail at WARN. Any other failure is `ResourceExhausted`, its
  detail logged at ERROR here: 503 `ServerBusy` with `Retry-After: 1`.
  Never an `Ok` tile with nodata in its place: the rendered and meta-tile
  caches keep every `Ok` tile with no TTL, and an explicit-time response
  is browser-cached for a day, so a gap from a short storage outage
  outlived it. EDR position passes every transient class through
  (`ErrorClass::is_transient`), never a null. Pinned on an object store by
  `a_store_that_stays_unavailable_fails_the_reads_as_unavailable` over
  `ds_storage::test_util::FailingReads`, on STAC assets by
  `tile_ranges_the_asset_host_keeps_refusing_are_unavailable`, and through
  EDR, WMS and Maps by `server/tests/geotiff_unavailable_store.rs`, which
  builds its engine with `GeoTiffEngine::remote_for_test` (feature
  `test-util`).
- **`Refused`**: the store refused the range for good, typed by
  `DataStore::get_range_or_refusal` (object store) or
  `read_http_range_answer` (STAC assets) as a `ds_storage::RangeRefusal`:
  404, 416 or a response whose total size ends before the range, or
  401/403. Never retried, and recorded in the source's `ObjectHealth`. A
  gone object's tile is nodata at once; a forbidden one fails the read
  with `ResourceExhausted`. See "Objects gone after the scan" below.
- **`Decode`**: the bytes arrived but do not decode. A logged nodata gap at
  once, not retried: the compressed cache already holds the same bytes.
- **`Fatal`**: decode admission, the deadline and an invalid tile layout
  fail the read at once and are never retried. Admission and the deadline
  fail the request in every API; an invalid layout fails a map render, but
  on EDR it is the #858 unreadable-file null (see EDR below). A fetch
  closure passes the storage bridge's `DeadlineExceeded` through unchanged
  (`range_read_error`), so a deadline is never retried or reported as a
  failed store.
- An empty tile (`byte_count == 0`) is no failure: nodata, without I/O.

The poll-time pre-warm (`prewarm.rs`, `reader::fetch_encoded_range`) is not
a read under this policy: it caches only bytes that arrived and logs a WARN
for reads that failed, so it can neither fail a request nor insert a gap.

## Objects gone after the scan (#1074)

A remote object deleted, truncated or forbidden after the scan catalogued
it answers its tile ranges with a refusal (`Refused` above). What happens
depends on the kind:

- **Gone (404, 416, shorter):** the request that meets it draws those
  tiles as nodata (EDR: nulls with 200), as engine-odim draws a missing
  volume. The refusal is set once in the source's
  `reader::ObjectHealth`, which every clone of the catalog entry shares,
  and later reads of that object make no I/O. Every catalog accessor skips
  the entry at once (`FileEntry::is_gone`): `Catalog::select_timestamp`,
  so `resolve_time` and `get_raster_tile` still share one selection (#507),
  `Catalog::live` for `RasterInfo` and `data_age`, and `filter_by_datetime`
  for EDR. The request path never builds a catalog; it writes only that
  atomic. `note_object_health` runs after each read (a drop guard on the
  map path), logs a WARN once per object and refreshes the `RasterInfo`
  snapshot.
- **Gone before the header was read (#1119):** a STAC stub's metadata load
  types its HEAD and header read as tile reads are typed
  (`http_range_refusal`, one home). A 404, a 416 or an object shorter than
  the listed `file:size` is set by `settle_stac_load` in the stub's own
  `ObjectHealth` (`FileState::Stub { health }`), so the entry is gone at
  once and the screen keeps it by href and size like any gone object.
  `is_metadata_loaded` counts a gone stub as nothing to load. The map that
  met it draws nodata; an EDR query answers without the timestep.
- **Removal:** the next catalog swap screens the catalog
  (`gone::GoneObjects::screen`, from `do_scan` before the `max_files` trim,
  from `store_stac_catalog`, and in `ensure_entries_loaded` before a query
  counts its window's cold items), removes the entry and keeps it, keyed by
  path (object key or asset href) and size. An object-store listing that
  still names the key as the same version (`FileEntry::lists_as`, #1055)
  reuses the kept entry without a header read, and the screen removes it
  again; a key the complete listing no longer names, or names as another
  version, ends the record and the new object is read. A STAC listing that
  still names the href with that `file:size` adds a stub, which the screen
  removes; a new href or size is a new object. A same-size STAC rewrite
  under the same href is not told apart: its listing carries no version.
- **Nothing left:** a map or map tile over an empty catalog, before the
  first file or after every file is gone, has no timestep to select.
  `get_raster_tile` answers `LocationNotFound("No data available for this
  collection")`: a 404 with that message in Maps and Tiles, while WMS draws
  its error tile. Never an `Engine` error, which is an opaque 500 there
  (#1136, `empty_catalog_map_is_not_found`).
- **`content_version`:** 0 until a timestep the screen removed holds an
  entry again, then it moves before that catalog is stored. Renders cached
  under the timestep may hold the gap, or the frame the time snapped to.
  Do not move it on every drop: a rolling-window bucket deletes frames all
  the time, and each move leaves every render the collection cached unread.
  It also moves once per poll that finds a catalogued timestep holding
  another object (`Catalog::republished_since`, #1055): a new key winning
  the timestamp, an object overwritten in place, a local file replaced by
  rename. That move comes right after the catalog store, never before, or a
  request reading the new version could cache the old object's pixels under
  it. The version is the sum of the two counters.
- **Forbidden (401/403):** the read fails with `ResourceExhausted`, a 503
  in every API, without retries. It is the server's credentials or a
  policy, not the data: a nodata tile would mislead and would stay in the
  no-TTL caches after the fix (the #1051 lesson). Counted in
  `ObjectHealth`, never marked gone, so the timestep stays: dropping on it
  would empty the catalog. A WARN at most once a minute per collection
  (`gone::ForbiddenWarnings`); `note_object_health` runs before an EDR
  query returns the error, and from the drop guard on the map path.
- **Local files (#234):** never take this path, and have no
  `ObjectHealth`. The scan opens every file it catalogues (#204) and every
  read uses that handle, never the path: map renders, the u8 fast path,
  overviews and EDR. A file deleted after the scan serves the bytes
  catalogued, without error, until the next scan, whose listing leaves it
  out; a file re-created under its name is a new file. A permission change
  after the scan changes nothing. `local_removal_tests` pins this: a change
  that opens the path per read brings back #234's per-request `Cannot
  open` error, and must give local files the gone path first.
- **Never memory-map a local file.** Reads are positional (`pread`,
  `seek_read` on Windows) through `local_file::LocalFileReader` under an
  8 KiB `BufReader`, ending at the length the file was opened with. A read
  before that length that finds the file's end is a `local_file::Shortened`
  error (`is_shortened`, kept through the decompressors), which
  `reader::decoder_read_error` answers as a failed read:
  `ResourceExhausted`, a 503 in every API and EDR, with a WARN at most once
  a minute, until the next scan sees the new size and mtime. Every other
  local decode or read error stays `Engine` (a 500, WMS's error tile, an
  EDR area timestep of nulls), including offsets past a whole file's end.
  A mapping turns the same read into SIGBUS, which no error path catches. Against reading a mapping, measured on the
  fixtures: decoding every tile of a file within 0.3 % (decompression
  dominates), one cold tile read 2–12 µs more, a decoder open on the last
  overview 3–8 µs more. The price is one open descriptor per catalogued
  local file, which `max_files` bounds: the server raises its soft
  `RLIMIT_NOFILE` to the hard limit at boot and warns under 8192
  (`server/src/fd_limit.rs`), since a 1024 soft limit does not hold a few
  local collections of a day's 5-minute frames each.

## Rendering gotchas (hard-won)

- **Mask IFDs are not overviews.** GDAL puts the overviews of an internal
  mask (NewSubfileType bit 4) after the image's, at the same sizes, so the
  metadata reader skips them; the mask itself is not applied. Fixture:
  `tests/fixtures/mask-cog/`.
- **Overview selection:** pick overviews with bounded upscale
  (`select_overview`, `MIN_OVERVIEW_FRACTION = 0.5`) — selecting full-res
  just above the largest overview caused 36 MP decodes for desktop WMS.
- **Edge-tile decode stride (#458):** the tiff crate clips the rightmost
  tile's data to its clipped width; indexing it with the full tile-width
  stride shears the data (venetian blinds / displaced east column). Local
  paths use the clipped width (`local_tile_data_width` in `src/reader.rs`);
  remote tiles are padded to `tile_width`. When zoom-out artifacts appear,
  bisect decode vs resample vs projection before theorizing.
- **u8 fast path (#206):** the map-render path produces `RasterValues::U8`
  for local u8 sources with an integer u8 nodata (`reader::read_bbox_u8`,
  self-gating with `Ok(None)` → boxed-f64 fallback).
- Low-zoom domain guard: `OutputCrs::footprint_pixel_window` (ghosts, #453),
  through `map_read::footprint_window` (see Map longitudes below);
  `ProjectionGrid` error probing must reach tile edges (#448 — the curtain
  bug was invisible on low-res fixtures; reproduce at production
  resolution).

## Map longitudes (#1540)

A map's longitudes are the view's: within ±180° in CRS84, past 180° where
Maps unwraps a box across the antimeridian (#828) or the WMS meta-tiling
passes a tile past it, a turn on in a world copy, EPSG:3035's inverse frame
(170°W to 190°E). `get_raster_tile` unwraps a `west > east` box first, then
moves the view into the raster's own frame by the EDR queries' rules
(#1442), in `map_read`, so GetFeatureInfo (EDR position) answers what
GetMap, Maps and Tiles drew:

- **Geographic source:** every node of the coarse grid moves by the same
  whole turns, those that bring the view's middle within half a turn of
  the raster's middle (`MapRead::source_pixel`), so its columns are
  continuous across the raster's seam and lie on the raster. Never move
  each node into the frame on its own: on a 0–360° raster every view across
  0° would put a turn's jump between two nodes. Never leave a world copy's
  nodes where the view puts them either: a turn off the raster,
  `ProjectionGrid::estimate_error` skips every probe (it counts only those
  within a raster's size of it), the grid never refines, and a Web
  Mercator copy drew up to 70 % of its pixels unlike its twin
  (`a_geographic_world_copy_draws_as_its_twin`,
  `a_global_raster_two_turns_away_draws_the_edr_position`). The windows are
  `area::native_windows` of the view (one, or two across the seam, its
  last columns then its first). Where the moved view meets a copy of the
  raster a turn from its own columns (across its seam, or a view wider
  than a turn), `resample_nearest` takes a column no window holds a whole
  turn on or back (`MapRead::col_period`). The byte path reads every
  window as bytes or none.
- **Projected source:** each node's longitude goes within half a turn of
  the CRS's central longitude (`area::in_frame`, the rule of
  `area::source_longitude`, the centre found once per read), as EDR
  position's point does, so a Lambert cone centred on 180° draws -179.9°
  from its own side (#1114). Its one window is `bbox_to_pixels` of the view
  moved by whole turns (`area::whole_turns`) to within half a turn of that
  longitude.
- **Overviews:** each level counts the pixels of the windows a render of it
  reads (`TiffMetadata::select_overview_by` over `MapRead::dims`), and two
  full-resolution windows hold `MAX_MAP_PIXELS` together
  (`reader::check_map_pixels`). Counted by `bbox_to_pixels`, a whole-world
  view of a 0–360° raster took half its columns and read full resolution.
- **Footprint guard** (`map_read::footprint_window`): on geographic and Web
  Mercator output the envelope moves by whole turns to the view, the
  nearest copy as the guard always took it, joined with the copies a turn
  either side whose longitudes meet the view's. A raster across the
  antimeridian draws in a view from 180°W and on both edges of a
  whole-world view, and a world copy (a WMS meta-tile past ±180°) draws as
  its twin, geographic or projected (`world_copies_draw_as_their_twins`).
  Never test a copy by the guard's margin: a copy just past the view's edge
  joined a window across the whole view and the grid refined all of it
  (`a_copy_past_the_view_edge_joins_no_window`). Where both copies do meet
  a view, its whole width is refined: a whole-world view of a Lambert cone
  on 180° makes several times the projections one edge did.
- **Unchanged inside the frame:** a view inside the raster's frame reads the
  window it read before, moves no node or column, and `resample_nearest`
  takes its one-window loop, the loop before #1540: a lookup through the
  windows and a turn per pixel cost the byte path 5–12 %, now within noise.
  `map_read_tests` pins 80 such renders of rasters from 180°W, and regional
  ones, by the hashes of their tiles before #1540, through every output CRS
  and the byte path. Its seam tests compare a raster from 0° with one from
  180°W, and each pixel with EDR position.

## EDR

Position + area queries. Nearest-neighbour sampling of the source grid.

**No echo (#1437):** `[geotiff] undetect` names the raw "no echo" value, by
config only: no GeoTIFF tag states it, and neither a parameter's name nor a
frequent value is evidence of it. EDR maps it to null after the read
(`TiffMetadata::is_undetect`, in `query_point` and `query_grid`), as
engine-odim answers `undetect`. The map reads never see it, so a rendered
image and an engine wrapping the `MapEngine` (nowcast, period, whose sums
need a measured zero apart from nodata) are unchanged. Never fold it into
`nodata`, which would mask it on maps too.

Area (and radius) answers the grid `area::AreaGrid` gives the polygon's bbox
on the first matching entry's grid (#1435), at native resolution: no
`QueryPolygon::fit_grid` coarsening (#1436), which would need overview
selection.

- **Geographic (CRS84) source:** the native pixel window of the bbox, like
  GRIB. Its pixel centres are the axes, in CRS84; each cell is masked by its
  centre. `area::native_windows` places the bbox's arc in the raster's own
  frame (`lon_arc` round its middle) before `bbox_to_pixels`, never the
  sweep from `west` to `east` through 0° (#1442): across the antimeridian a
  regional raster answers the side it holds, one stored past 180° its own
  columns, and any raster whose seam (its western edge a turn on) lies in
  the arc is split there: a global one reads two windows, its last columns
  then its first, a near-global one each piece clamped. No column is read
  twice, nor more than the raster's width: on a seam half a pixel off ±180°
  (ERA5/GFS edges at -180.5°/179.5°) the pixel centred on ±180° meets both
  ends of a whole-world arc and is read once. `x` ascends from the
  bbox's west, on past 180° across the antimeridian
  (`ds_core::geo::ascending_longitudes`, #1679), which names that pixel
  180° from the west and -180° from the east; the centre-in mask reads it
  through `crs84_lon` and keeps it.
  The budgets count those columns.
- **Projected source:** a regular CRS84 grid, `QueryPolygon::grid_axes`'
  cell centres over the bbox clipped to the raster's CRS84 envelope
  (`footprint_envelope`: a bbox past the raster answers the raster's part,
  one missing the envelope is the 404 of #809), masked by `cell_mask`. Each cell is
  the native pixel holding its centre, through a coarse `ProjectionGrid` and
  `resample_nearest`: never one CRS transform per cell (root Critical Rule
  5), never interpolated (radar classes stay the file's values). Axes along
  the window's middle row and column, as before, put corner cells up to
  12 km from their data, so a client reading or drawing them by `x`/`y` was
  wrong.
- **Step:** a native pixel's ground size in degrees
  (`area::pixel_ground_size` at the grid's centre: a column's for
  longitude, a row's for latitude), its longitude step at the grid's
  latitude nearest the equator, where a degree of longitude is longest. No
  cell anywhere is wider than a pixel, so nearest sampling skips none;
  poleward cells are finer, which costs cells (18 % more over 60–70°N).
  Never the envelope's span over the window's pixels (7 % coarser per axis
  where the grid is rotated, one pixel in seven skipped), never the
  centre's latitude (85.6 % of the pixels reached at 60–61°N over a
  60–70°N box), and no latitude step for a polar cap's longitude (a cap
  1 / cos(edge) times the cells: -180,85,180,90 on 3 km polar LAEA was a
  2.5 M cell 400, now 218 k). The 4° × 1.3° box at 68°N on 250 m TM35FIN
  is 684 × 581 cells and reaches 99.6 % of the pixels in it.
- **Read window:** `area::source_window`, the pixels the cells take, from
  the projection grid's own positions: exact by construction. No cell on
  the raster, a bbox in a corner of the envelope that a rotated raster
  leaves empty, is the same 404 from `plan`
  (`ds_core::footprint::require_polygon`, #809), before any read or STAC
  load, never a 200 grid of nulls. A polygon that reaches the raster between
  cell centres is a 200 of nulls. A position off every frame is a 404. Never `GeoTransform::bbox_to_pixels` of the bbox: its 21 samples
  per edge miss a parallel's projected bulge at the central meridian on a
  wide bbox, and the rows it missed answered as nulls.
- **Frame:** `area::lon_arc` intersects the bbox's and the envelope's
  longitude arcs and places the result within half a turn of the source's
  central longitude: an antimeridian-crossing bbox is one arc, not the long
  way round (which made the whole raster answer as nulls), and an LCC
  forward, not periodic in longitude (#1114), gets the longitudes it is
  meant for. A bbox nearly a whole turn wide whose gap lies inside the
  envelope meets it in two pieces: the answer is the shorter arc joining
  them, the envelope's side, its gap's cells masked, never the arc round the
  bbox (-179,10,179,20 over a raster at 170–190°E: 220 cells wide, not
  3925). A zero-width piece beside a real one is dropped.
- **Position** takes its point's longitude by the same rule
  (`area::source_longitude`: `ds_core::geo::lon_within_half_turn` round
  `area::frame_centre`, the CRS's central longitude or a geographic
  raster's middle), so -179.9° on a Lambert cone centred on 180° reads the
  pixel there, not one a turn away on the cone (#1442). WMS
  GetFeatureInfo asks position, and the map path follows the same frame
  (see Map longitudes above, #1540).

`AreaGrid::new` settles the answer's extent and cell count without
allocating either; `AreaGrid::plan` runs every budget on them before the
axes, the projection grid or the result are allocated or a file read:
`ds_core::feature::check_mask_budget` for a polygon over the answer's cells
(#889; over 20 M edge tests is a 400, as on GRIB and QueryData; a rectangle
is exempt, a radius query's 65-vertex circle trips it past about 307 k
cells), `check_area_budget` over `timesteps × ny × nx` (#858), and for a
projected source its read window, which each timestep reads whole, against
`MAX_AREA_VALUES` pixels, a 400 naming the source pixels. A projected
answer can hold more cells than its window has pixels (the whole TM35FIN
fixture: 882 × 372 cells from 480 × 360 pixels), so a polygon or a
timestep count the native window passed can be a 400. The STAC pre-load
check below is the same call.
Per timestep, only a file that cannot be read (`Engine`, `Storage`, `Io`:
`is_unreadable_file`), such as a local file that fails to open or decode or a
remote file with an invalid tile layout, becomes logged nulls; any other read
error fails the query — client errors stay 400, admission/deadline 503/504. A
remote tile fetch is no unreadable file: one that still fails after its
retries is `Unavailable` (429, 502, 503, 504) or `ResourceExhausted`, so the
whole area query is a 503 and never a timestep of nulls with HTTP 200 (#1051,
#1523). Remote bytes that do not decode are
nulls in that tile's cells. Position follows the same policy: a failed remote
fetch is a 503, an undecodable tile or an invalid tile layout a null. On a
STAC source a query first loads the metadata of the cold items in its window,
bounded and concurrent (see STAC metadata loading above). The area and mask
budgets need the window's grid, so on a STAC source they also run before
those loads, on the window's first entry, which loads alone first when it is
cold (#1075).

**Frame reads (#1495).** Position and area read their window's frames
through `frames::read_frames`, jobs of `ds_executor::field_jobs::run_field_jobs`
on the query runtime, each inside `block_in_place` and under the query's
deadline, and place each result by its frame's index, so the `t` axis keeps
the catalog's order.

- **Position:** `frames::position_frame_reads` gives `REMOTE_FRAME_READS`
  (8) when an object store serves every frame
  (`DataSource::reads_from_object_store`), else 1. Eight frames reserve
  eight tiles, about 24 MiB for 512 × 512 Float32.
- **Frames decoded in process** (a local file, or a remote file the scan
  downloaded whole) read one at a time. They have no round trip to
  overlap, and each cold decode reserves its tile plus the decoder's
  64 MiB cap: eight would hold half the default decode budget per query.
- **STAC assets** (`HttpDirect`) read one at a time. reqwest reads them
  outside `ds_storage`'s host limits and 429 back-off.
- **Area** reads one frame at a time (`AREA_FRAME_READS`). Its tiles are
  fetched on the process-wide `TILE_FETCH_POOL`, which cold map renders
  share, and eight area frames at once would starve them, the #240/#243
  convoy.
- **A `datetime` list** (#1522): api-edr queries its instants side by
  side, up to 4 (fewer on a host with fewer EDR query slots), each an
  engine query of one frame in an EDR query slot of its own. So a list reads as many frames at once as that many separate
  requests would, an area's on the tile pool included, never more than EDR
  admits.

A job builds its frame's whole answer (an area's resampled cells), never
keeping a decoded window past it, and owns what it reads (`frames::Frame`,
the `Arc<SourceTileCache>`, an `Arc` of the area plan): it is a task of its own. The
error rules above are applied inside the job, so a fatal error stops new
reads and the running ones drain; `note_frames_health` runs for the window
once the reads end, before an error returns. Pinned by `frame_read_tests`
(eight position reads in flight over a delaying
`ds_storage::test_util::SlowReads`, one area read, each frame of a
multi-frame answer equal to that frame alone, no read past the deadline).
Their remote engine is `GeoTiffEngine::remote_for_test`, public under the
`test-util` feature for the server's tests (`geotiff_unavailable_store`,
`edr_datetime_list_reads`), a dev-dependency feature only. Tests decode into the process-wide decoded-chunk cache for the
rest of the suite, and a test reading its own chunks back fails once their
shards are full of others' (about 200 MB resident did it). So the
read-back tests run in a process of their own (`alone_in_a_process` in
`reader.rs`), and a test that decodes many tiles reads small ones and drops
its engine's chunks when it ends (`decoded_cache::forget_for_test`).

Encoded remote tile ranges are validated before fetching: each is capped at
64 MiB and included in decode admission alongside raw and boxed output buffers.
Direct HTTP range bodies are also streamed with the requested length as a cap,
including when the origin omits Content-Length or ignores Range. Invalid tile
index arithmetic fails the read before any I/O, which on EDR is the
unreadable-file null above; fetch and decode failures follow "Remote tile
read failures" above.

Interactive render deadlines propagate through Rayon tile fetching to both
object-store and direct HTTP range/body reads. All retries share one absolute
end time; deadline errors stop retries and fail the request with 503 rather
than becoming nodata gaps. Background scans have no render deadline. Their
full-download fallback uses `FetchBudget::Background` (120 s), so
object_store's retry of a stalled body gets to run (#1011). The scan's
header reads and downloads read through `store.for_background()`: no
request waits on them, so they hold at most half a bucket's permits
(#1530).
