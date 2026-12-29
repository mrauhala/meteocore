# engine-odim crate — Claude Instructions

ODIM_H5 weather-radar engine: COMP (Cartesian composites) and PVOL (polar
volumes). Read the root `CLAUDE.md` first — the poll loop runs on the
background runtime and the HDF5 scan may use `spawn_blocking`, but never
around `ds-storage` calls (Critical Rules 6–7).

## PVOL per-site collection model (#281)

- **One source → N collections.** A single `engine_type = "odim-volume"`
  config scans a directory / S3 prefix of `.h5` polar volumes spanning a
  radar *network*, then expands into one OGC collection per radar site
  (ODIM `nod`), id `{base_id}-{nod}` (e.g. `radar-fi-volume-local-h5-fivih`).
  There is no network-level aggregate raster collection.
- **The engine owns the source; views serve the per-site APIs.**
  `PolarVolumeEngine` (`src/volume_engine.rs`) does the scan, parse cache,
  and poll loop. Each site is served by a cheap `PolarVolumeSiteView` over
  the engine's shared `Arc<ArcSwap<Catalog>>`, so all views see poll
  refreshes for free. The engine implements only `FeatureEngine` (the
  inventory below); per-site `EdrEngine`/`MapEngine`/`VolumeEngine` live on
  the views.
- **Base id = site inventory (Features).** When the source's `apis` includes
  `"features"`, the owning engine is registered as a `FeatureEngine` under
  the base id — one Point Feature per radar site (id = NOD, geometry =
  antenna, properties = `name`/`wmo`/`quantities`/`elevation_angles`/
  `coverage_radius_m`/`beamwidth_h_deg`/`beamwidth_v_deg`/
  `nyquist_velocities`/`quality_tasks`/`latest_volume_time`/`volume_count`/
  `collection`). A new property also goes into `feature_version_of`.
  `quantities`/`elevation_angles` use `PropertyValue::List`.
  `GET /features/collections/{base}/items[/{nod}]` supports
  bbox/limit/offset/datetime (`datetime` = a volume inside the interval,
  `any_time_in_interval`). Each site view's EDR `/locations?datetime=`
  (`location_time_filter`, #932) lists its site by the same rule over the
  same volume times, not by its temporal extent: a window between two
  volumes matches nothing, as `/locations/{nod}` would answer 404 there.
- **Auto-split happens in `server/src/admin.rs`** (`load_collections`, the
  `"odim-volume"` arm): build the engine once, enumerate `engine.sites()`
  (`(nod, label)` pairs), register one view per site (cloning the base
  `CollectionConfig` with per-site id/title). Site discovery is a scan
  snapshot. The server's recovery loop registers a site a later poll finds,
  local or remote, an initially empty source included, within 30 s of that
  poll, reusing the engine (#1462, `crates/server/CLAUDE.md`). A site whose
  volumes leave the catalog keeps its collection until an explicit reload
  or, opt-in, `forget_sites_after` (below), `Degraded` in `/health` (#1511). Its view then has no `by_site_meta`
  entry (`PolarVolumeSiteView::listed`), so it serves this until its
  volumes return:
  - WMS lists one layer under the site's id, with the default style, no
    quantity children and no dimensions.
  - Its maps are empty (#1516). `resolve_time` answers `None` for every
    time, and `get_raster_tile` draws an all-nodata tile for `None` in
    every layer, a named quantity and CELLS included. WMS GetMap, Maps and
    Tiles serve it as the empty image of a view without data
    (`x-cache: EMPTY`), never `immutable`, since no time is drawn exactly.
  - Only the `None` key holds the empty map, which no volume draws under.
    So a volume that comes back at a time already asked for, a backfill,
    draws: neither the rendered and meta-tile caches nor an HTTP cache
    keep the empty map under a time.
  - A render at a time fails `LocationNotFound`: its request resolved
    against a catalog that still listed the site, and no cache keeps a
    failure. Never draw the empty map for a time.
  - The reverse race: a listed site's render without a time fails
    `ResourceExhausted` (503, never cached). `resolve_time` gives a listed
    site a volume's time for every request, a time before or past every
    volume included, so `None` reaches it only from a request keyed while
    the site was kept. Drawing the returned volumes under that key would
    serve them as current in the site's next outage. So a site view's
    `get_raster_tile(None)` never means the latest volume: a caller that
    wants it passes `resolve_time(None, None)`, as the tests do.
  - 3D Tiles' `resolve_volume_time` still echoes the time, as the trait
    asks, and its reads fail.
  - EDR answers 404 for `position` and the site's location, and lists no
    location.
- **What may become a site (#1619, `src/sites.rs`).** Every `NOD` a scan
  accepts becomes a collection the server by default keeps until a reload, so
  `sites.rs` bounds them:
  - `is_url_safe_nod`: ASCII alphanumeric, 1 to `MAX_NOD_LEN` (16).
  - `[odim] max_sites` (default 256) caps collections, not one scan's sites:
    each `PolarVolumeSiteView` and each site the server lists as registered
    (`RegisteredSite::slot`, `hold_site`) holds the site's `SiteSlot`, and
    `SiteSlots::held` counts the sites whose slot is held, in the catalog or
    not. So changing `NOD`s cannot add sites one after another, and a reload,
    which registers only the catalog's sites, frees the others' places with
    them. Anything that keeps a view or a slot keeps the place. A source
    whose `apis` names only `features` keeps no views, but its registered
    sites, each a `/health` entry, hold their slots all the same.
  - `sites_over_cap` gives free places to the sites of the catalog being
    replaced, then to those with the most volumes. A site below a prefix that
    failed to list keeps its place.
  - A site past the cap has all its volumes in `ParseCache::left_out`, so
    they are read once, and `back_in_catalog` takes none of them back until
    it has a place. `ScanMetrics::sites_over_cap` is the last scan's count,
    `pvol_sites_over_cap` on `/metrics`;
    the WARN comes at most once an hour.
  - `[odim] nod_key_pattern` (`NodKeyPattern`) checks the `NOD` against the
    end of the file's key. It fails closed: a key of another shape confirms
    no radar. A refused volume is remembered in `left_out` too.
  - `[odim] forget_sites_after` (off by default, at least a day): each good
    scan tells `AbsenceClock` which held sites it lacks, and
    `sites_to_forget` names those absent that long, for the server's
    recovery pass to drop. An outage must not (#1462, #1511): the clock
    moves only with the source's newest volume time (none in the future), at
    most an hour a step, and not on a scan that failed to list a prefix or
    to read a file. Never replace it by wall time since a site was last seen:
    the first radar back after a long outage would drop all the others.
- **Map metadata is a snapshot (#1485).** Each site's `RasterInfo` is
  built in `derive_site_meta` and kept in its `SiteMeta`, so a view's
  `raster_info_shared` is an `Arc` clone that swaps with the catalog; a
  site the catalog lacks answers `NO_SITE_INFO`. COMP's is built with its
  `CompositeCatalog` (the entries and the `RasterInfo` in one `ArcSwap`):
  only `times` follows a poll, the rest is the seed composite's and the
  config's. Never build a `RasterInfo` per call.
- `catalog_bytes()` (#1307) is computed in `derive_catalog`: each
  catalogued volume's parsed metadata once (the parse cache shares the
  `Arc`s), the parse cache's table and keys, its `left_out` memory, and
  `SiteMeta` with its `RasterInfo`, once per site. A new owned
  field in `PolarVolume`/`Sweep`/`PolarMoment` goes into its `HeapSize` impl
  in `pvol.rs`.
- **Scan metrics (#193).** `ParseCache` holds the parsed volumes with the
  `ScanCounts` atomics (`src/scan_metrics.rs`): `scan_source` counts every
  scan, the construction scan included, with its duration, and
  `build_catalog` each pending volume once its outcome is known: cached,
  parsed, read failure (a whole failed batch counts each file) or parse
  failure. `scan_metrics()` reads them with one catalog snapshot; the
  server turns them into `pvol_scans_total`, `pvol_scan_volumes_total`
  and the catalog gauges. Do not name a family `*_cache_hits_total` for
  the parse cache: the dashboard reads every such family as a byte-bounded
  cache. A volume the catalog leaves out is read once and not counted after
  that (`ParseCache::left_out`, Retention below). `storage_bytes_read()` is
  the source store's counter, shared by every clone of the store (pixel
  reads, cell warm-ups), and COMP's `OdimEngine::storage_bytes_read` the
  same over its catalog's locations. `site_timelines()` gives each site's
  newest volume time and measured interval; `admin::radar_site_ages` ages
  them at `collection_data_ages`' one `now` and lists every Ready
  `{base}-{nod}` health entry, so a site whose volumes all left the
  catalog reports `collection_has_data` 0. Radar sites never alert: their
  data age series carry `alerting="false"` and the rules exclude it, so
  `odim-volume` is not in `DATA_AGE_ENGINES` and takes no
  `expected_interval` (see `crates/server/CLAUDE.md`).

- **`where/rstart` changes unit with the file version** (`pvol.rs`
  `rstart_metres`): kilometres up to V2.3, metres from V2.4 (Table 4 of each
  ODIM_H5 specification), and kilometres when the root `Conventions` is
  missing or unrecognised. `Sweep::rstart` is always metres; `rscale` is
  metres in every version. Tested on `testdata/pvol-rstart.h5`.

## `how` attributes and quality groups (#653)

- `pvol::read_how` fills `Sweep::how`: `beamwidth_h`/`beamwidth_v`
  (`beamwH`/`beamwV`, else `beamwidth`) and `nyquist` (`NI`). The sweep's
  `how` group overrides the root's, and within one level the specific name
  comes before `beamwidth`. Absent, an array, non-finite or ≤ 0 is `None`.
  Never fill it with a typical width or a velocity computed from the PRF and
  wavelength.
- Producers differ: FMI and SMHI state `NI` per sweep, single-sweep files
  often at the root, MET Norway's reflectivity volumes nowhere.
- `Sweep::quality` and `PolarMoment::quality` hold each `qualityK` group's
  `how/task` and `what/quantity`, not its array, gain or offset: provenance
  only. They are no parameter and no map layer.
- Of these only the vertical width leaves the crate besides the Features
  properties: `RadarSiteInfo::lowest_beamwidth_v_deg`, for #642. Nothing
  reads it yet. `SWEEP_ENVELOPE_TOL_DEG` (1°) is a sampling policy and does
  not follow the stated width.
- Composites' `how` and quality groups are not read.
- Fixture: `testdata/pvol-how-quality.h5`. `pvol-cold-batch.h5`,
  `pvol-rstart.h5` and the DMI composite carry none of these.

## Parameters & labels

- **Parameter = bare ODIM quantity** (`DBZH`, `VRADH`, `ZDR`, `RHOHV`, …) —
  NEVER `<nod>:<quantity>`. The site is the collection, so the site has no
  place in the parameter name. This also lets WMS styling key off the
  quantity: `[[wms.parameters]]` (name = bare quantity) on the source config
  is inherited by every site.
- **Labels come from the quantity dictionary** (`src/quantities.rs`): the
  bare quantity stays the parameter *id*; the human label and unit come from
  the dictionary (e.g. `DBZH` → "DBZH — Reflectivity (horizontal)", unit
  dBZ; `1` for a dimensionless quantity, #273, never empty, never scaled to
  %); unknown codes fall back to the bare string. WMS layer `<Title>`s are
  prefixed with the site place name via `RasterInfo.layer_subtitle` (ODIM
  `/what` PLC).
- **COMP projdef earth figure (#1243).** `proj::figure` follows PROJ
  9.8.1's CRS rules, each pinned to `cs2cs`: `+R=` sphere overrules all;
  `+ellps=` (all 46 `proj -le` names, `NAMED_ELLIPSOIDS`, case-sensitive)
  or `+datum=` (10 PROJ datums; `ire65` = EPSG Airy Modified 1849, not
  `mod_airy`); `+a=` + first of rf/f/es/e/b, `+a` alone = sphere; nothing
  = WGS84. Unknown names, shape without `+a`, prolate figures, `+R_*`,
  and a name beside axes (PROJ resolves that per parameter) are errors —
  never a WGS84 guess. Datum shifts are not applied. `stated_epsg` still
  requires literal `+ellps=GRS80` + exact parameters; GRS80 by axes or
  datum is the figure but no EPSG claim. SMHI's composite is Bessel: its
  corners match the file's to ~20 m on Bessel vs ~200 m on WGS84.

## Rendering

- **Resampling is configurable** (`[odim] resampling`,
  `OdimConfig.resampling`). The per-site Cartesian render (`polar_sample`;
  WMS/Maps/Tiles) defaults to **`nearest`** — each output pixel takes its
  single enclosing polar cell, preserving every gate's value.
  `resampling = "bilinear"` blends the four surrounding `(ray, bin)` cells
  (`bilinear_cell`), smoothing the radial wedge structure far from the radar
  (#186) at the cost of softening peaks. A cell's value sits at its centre,
  so a pixel there draws what nearest draws. The flag flows engine → every
  view.
  It does NOT affect: the COMP composite render (always nearest), EDR
  position/area queries (always nearest — a point query wants the
  measurement), or the 3D Tiles products (those sample nearest, then
  `ds-3dtiles` applies its own 3-D `smooth_grid` blur; the point cloud is
  raw).
- **COMP composites: one fetch and decode per file** (`OdimEngine::load`,
  `COMPOSITE_CACHE`, `[memory.caches] odim_composite`), shared by renders and
  EDR. A request waits for another's fill until its deadline
  (`get_or_insert_with_until`, #1399), then `DeadlineExceeded`; the fill
  lands for later requests, and none starts past the deadline.
- **EDR reads a query's composites a few at a time (#1495).** Position and
  area run `CompositeReader::load` per catalog entry as jobs of
  `ds_executor::field_jobs::run_field_jobs` (`edr::read_frames`), each a
  task of the query runtime inside `block_in_place`, so a wait in
  `COMPOSITE_CACHE` for another request's fill of the file holds no worker
  of the runtime that fill may need (#1200), and the single-flight still
  shares the fill. Each result is placed by its entry's index.
  `edr::frame_reads` gives `MAX_FRAME_READS` (8) over a remote catalog and
  1 over a local one, which has no round trip to overlap.
- **A query's composite reads past its first are budgeted (#1495).** A
  read holds the file and the decode (about 1.25 × the decoded array, 87 MB
  for OPERA's 4400 × 3800 grid) until its composite is cached.
  `edr::FrameAdmission`, made per query, admits only the reads that fetch
  themselves (`CompositeReader::load`, `load_admitted`):
  - A resident composite, or another request's fill in progress, is joined
    first, holding nothing (`get_value_or_guard_untracked` until the
    deadline): no HEAD, no admission.
  - A read that claims the fill takes its HEAD under the claim and tries
    `try_admit`, which never waits: the query's one unbudgeted read, as
    when a query read one composite at a time, else the file's size plus
    `seed_decode_bytes` from `read_budget::BUDGET` with
    `try_reserve_background`, which leaves half the budget to the PVOL
    walks and counts no rejection. Admitted, it reads and decodes under
    its claim.
  - Without room it gives the claim back, waits on a condvar for the
    unbudgeted read until the deadline (`admit`), never refused, then
    fills or takes what another request filled meanwhile.

  So no read waits for admission holding a fill claim: map renders and
  other queries wanting the composite wait for a fill in progress, never
  behind a query's admission wait
  (`a_query_waiting_for_the_budget_holds_no_fill_others_wait_for`). An
  admission inside the claim would deadlock
  nothing, since an unbudgeted read only reads and decodes, but it held
  those renders past their deadline. Map reads pass no admission. An
  area's cell positions are placed once per composite geometry under a
  mutex (`AreaFrames`), a wait on computation only. The error rules below
  hold inside the job, and the first transient error stops new reads while
  the running ones drain. Pinned by `composite_frame_read_tests`, among
  them a child process at `MC_PVOL_READ_MEMORY_MB=0` whose GETs run one at
  a time and a query joining fills in progress with no HEAD or
  reservation. A test that reads back a composite it just put in the
  process-wide `COMPOSITE_CACHE`, or puts many in it, takes
  `hold_composite_cache_for_test`: fresh composites past the hot share go
  cold, and the next inserts evict them unread.
- **A COMP read that fails fails the request (#1496).** `fetch_bytes`
  returns a `FetchError`, and `FetchError::into_load_error` maps it:
  the fetch's own deadline stays `DeadlineExceeded`; a store that kept
  answering 429/502/503/504 stays `Unavailable` through
  `with_storage_context` (503, `Retry-After: 10`); any other failed read,
  a 401/403 refusal and a local read error other than `NotFound` included,
  is `ResourceExhausted` (503), its detail logged at WARN. All three are
  `ErrorClass::is_transient`, and EDR position/area fail the query on a
  transient error, never a null timestep that the answer's caches would
  keep; the map path propagates it, so WMS answers 503, not the error
  tile. A file gone since the scan (a typed 404 from
  `DataStore::head_or_refusal`/`get_or_refusal`, a local `NotFound`) or
  grown past `MAX_REMOTE_FILE_SIZE` is `LoadError::Withdrawn`, the one
  error both paths read (`OdimEngine::load` for maps,
  `CompositeReader::load` for EDR): EDR answers it as a null timestep
  (`LoadError::for_query`, an `Engine` error), as
  GeoTIFF's EDR answers a gone object; a map answers it `ResourceExhausted`
  (`LoadError::for_map`, 503, detail at WARN, #1506): the next scan drops
  the entry and the same time then draws its nearest file. A template
  probe never re-HEADs a file it found, so a read on either path asks it
  to (`TemplateProber::recheck`, `recheck_withdrawn`, only if the poll is
  not holding the prober's lock). Never the WMS
  error tile or Maps' opaque 500, which name a server fault, nor a nodata
  tile, which the no-TTL caches would keep. (GeoTIFF draws a gone object's
  tiles as nodata, but drops its entry at once, #1074; this catalog has no
  such state.) Bytes that do not decode are an `Engine` error: a null
  timestep in EDR, the error tile for a map. Never tell them apart by
  error text. Nothing failed enters
  `COMPOSITE_CACHE`. Pinned by `composite_read_failure_tests` and
  `a_wait_for_another_composite_fetch_ends_at_the_deadline`.
- **The sweep a map draws is `drawn_sweep`**: among the sweeps carrying the
  quantity, the one nearest `z` (`ds_core::vertical::nearest`: midway, the
  lower sweep), else the lowest. `polar_sample` and the site view's
  `MapEngine::resolve_elevation` share it, so WMS keys its caches on that
  sweep's rounded angle, renders at it (every `ELEVATION` drawing one sweep
  shares one entry, #1477), and GetFeatureInfo asks the position query for
  it and reads the sweep the map shows (#1064). A volume none of whose
  sweeps carries the quantity resolves to `None`, WMS's
  `InvalidDimensionValue`; a site without volumes echoes `z`. The position query matches `z` to one sweep
  exactly (`resolve_levels`), so the advertised first angle would read
  nothing on a split-cut scan whose lowest sweep lacks the quantity.
- **Pixel pre-warm** (`[odim] prewarm_sweeps`, default `1`; #461/#472).
  Pixel arrays are read lazily per moment (#289), so a moment's first render
  does a cold read (its byte ranges, #1047, else the whole `.h5`) **while
  holding a render-semaphore permit** —
  a client animating N timesteps fires N concurrent cold reads and some
  requests get cut off by the front proxy (intermittent "missing timestep"
  frames; retry works because the backend finishes and caches). Fix: the
  poll loop already holds each new volume's bytes; `prewarm_pixels` (called
  from BOTH arms of `build_catalog` — remote AND local; local page cache is
  reclaimed off-peak, #472) decodes the lowest `prewarm_sweeps` sweeps'
  **default quantity only** (`prewarm_requests`: `DBZH`, else `TH`, else
  the first — `default_quantity_of`, the same rule as the advertised
  `default_quantity` and the bare-layer render, #992), or the quantities
  `[odim] prewarm_quantities` lists (#1046, `Prewarm`: one a volume lacks
  is skipped, an empty name is `EmptyPrewarmQuantity`), straight from
  those bytes on the background runtime into `PIXEL_CACHE`. Warming every moment
  of the base sweep wrote ~a dozen arrays per volume and evicted the
  reflectivity frames; other quantities and EDR read lazily. Best-effort +
  additive (never marks known-bad; `PixelCache::contains` skips
  already-resident moments); bounded by the pixel-cache byte budget
  (`[memory.caches] pvol_pixel`). `0` disables; default `1` warms the base tilt
  (the standard reflectivity animation view). Each scan publishes the
  source's floor on the cache (`prewarm_floor`, #1309): 2 × the entries
  `prewarm_moments` names for every retained volume, weighed by
  `pixel_cache::entry_weight` from the sweep's shape and
  `PolarMoment::cell_bytes`, the decoded cell size read from the HDF5 type
  at parse, never a decode. A new `RawPixels` variant updates
  `reader::cell_bytes` too. A moment of a type it refuses (0) is warned of
  once per parsed file (`unsupported_moments`, #295).
- **Pixel cache policy (#992).** `PIXEL_CACHE` is filled ahead of reads, so
  it is built with `ByteBoundedCache::new_with_hot_allocation(…, 0.5)`
  (`PIXEL_CACHE_HOT_ALLOCATION`), not quick_cache's default 0.97. Under the
  default the hot ring kept whatever was inserted first after start, and
  every pre-warmed sweep shared a 3 % cold ring: evicted within minutes, so
  animation frames were cold multi-second reads against the 3 s render
  deadline. At 0.5 unread inserts get half the budget, first in, first out;
  a read promotes an entry to hot. Do not go below ~0.4: the hot target
  also caps the largest admitted entry (`0.5 × capacity / shards`, shards
  floored at ~31 × the 256 KiB entry estimate ⇒ ≥ ~3.9 MiB from 8 MiB up),
  and a 720 × 1000 f32 sweep (2.75 MiB) must fit — pinned by
  `full_f32_sweep_is_admitted_at_every_sensible_size`.
  Built `.with_ghosts().prewarmed()` (#1308); the loader counts misses with
  `PixelCache::record_miss(file_id, path)` so they are looked up among recent
  evictions.
- **Multi-moment walks prefetch per file (#994).** Every walk over several
  moments of one volume file — EDR profiles (`profile_targets`),
  `level_series` (volume-major: one volume's batch at a time, all levels
  and quantities), the cross-section (`section_plan`: gates computed once
  per cell, the sweeps they hit prefetched), the point cloud and voxel grid
  (`volume_moments`) — first resolves exactly the moments it will read with
  `Pixels::prefetch`/`load_moments` (one read, of the moments' byte ranges
  when they have a plan (#1047) else one whole-file GET, and one HDF5 open
  through `PixelCache::load_many`, #993 classification intact) and samples
  through
  `Pixels::batched`. Never loop `Pixels::moment` cold over quantities ×
  sweeps: each first miss of a quantity downloads the whole file again
  (V × Q GETs per request). A batch read must name every moment the walk
  samples — anything left out reads as nodata — so share the target helper
  (`level_target`, `slant_cell_moment`) between prefetch and sampler.
  Pinned by the `*_fetches_*_volume_file_once` tests (`file_fetches`).
  The batch's arrays outlive LRU eviction until the walk moves on to the
  next volume, so an EDR walk over every quantity (no `parameter-name`:
  `resolve_quantities` returns them all) holds one decoded volume per
  request, every quantity × sweep it samples, while it samples: 78 MB of
  arrays for a 41 MB FMI volume (160 moments), times the EDR queries
  running at once. The PVOL read budget counts it (next bullet).
- **EDR walks reserve their reads (#1041).** `read_budget::BUDGET`
  (`[memory.caches] pvol_read`, default 1024 MiB, a `ByteBudget`) admits
  every volume of `walk_volumes` before its file is read. It also admits
  the COMP EDR reads beside a query's first (#1495, above), in its
  background half. A batch with
  nothing read ahead reserves inside `load_moments_from`'s loader, once
  `load_many` has named the missing moments: their arrays at `sweep_bytes`
  (4 B/sample, twice FMI's u16 arrays: 155 MB for that volume), held with
  the batch until the walk moves on, and the bytes it fetches
  (`ReadPlan::bytes`, else `file_len`, the whole file again when a ranged
  read falls back) until they are decoded. Resident moments and held
  bytes cost nothing. A read ahead (`start_read`) reserves what it
  downloads (its cold targets' `ReadPlan` ranges, else the whole file,
  #1261) and their arrays with `try_reserve` when it starts, so its batch
  needs nothing more; ranges that turn out unusable reserve the whole-file
  read made instead. One with no room is not
  started, counts no rejection, and stops the topping up until the
  volumes before it are sampled: a volume behind never holds what the one
  before it needs, and the front then reserves as it reads. A walk thus
  reserves at most four volumes, about 750 MB for an all-quantity FMI walk
  reading ahead. A joined download (#1127) counts again for each holder.
  A reservation that does not fit fails the batch with `ResourceExhausted`
  (503) before it reads, marking nothing bad. Only EDR walks charge it,
  GetFeatureInfo's position query included: `volume_moments` (3D Tiles)
  and `Pixels::moment` (maps) pass no budget. Pinned by
  `a_batch_reserves_its_arrays_and_file_before_reading_them`,
  `a_ranged_batch_reserves_its_ranges_not_the_file`,
  `a_ranged_read_ahead_reserves_its_ranges_not_the_file`,
  `read_ahead_walks_read_no_further_ahead_than_the_budget_holds` and
  `edr_walks_charge_the_budget_mc_pvol_read_memory_mb_sizes` (a child
  process at `MC_PVOL_READ_MEMORY_MB=0`).
- **EDR walks over several volumes download ahead (#999).** The profiles
  and `level_series` of `site_coverages` and the sections of
  `site_trajectory` go through `walk_volumes`: `prepare` names each
  volume's moments first (`profile_targets`, `level_target`,
  `section_plan`), and for up to `MAX_WALK_VOLUMES_IN_FLIGHT` (4) volumes,
  the one being sampled included, what their batch will read of the
  remote files (a target neither resident nor known bad, no held bytes)
  downloads concurrently: the cold targets' `ReadPlan` ranges through
  `DataStore::start_get_ranges_or_refusal` (#1261), else the whole file
  through `DataStore::start_get_or_refusal`. A batch uses ranges read
  ahead only when
  they hold every moment it misses, else it reads as if nothing were read
  ahead; unusable ranges (file length changed, decode outside them) fall
  back to the whole file. Reads ahead are async tasks on the
  runtime that runs the query (`Pixels::handle` for a cross-section on the
  blocking pool, else the query runtime worker's own), never a rayon pool,
  a thread per file or a new `Runtime` (root Critical Rules 7 and 9). Each
  volume is then decoded and sampled in time order on the walk's thread,
  from the same batch the sequential walk reads (`Pixels::prefetch` with
  the downloaded bytes), and dropped before the next download starts: at
  most four volumes fetched or decoded per request, so up to
  4 × `MAX_REMOTE_FILE_SIZE` (64 MiB) of downloaded bytes per query, times
  the EDR queries admitted at once (`ds_executor::query_workers()`), plus
  about 3.3 MB of section cell geometry per volume (`SectionPlan`: 1024
  nodes × 100 levels × 32 B). The cap is a maintainer decision, pinned by a
  const assert. Errors map as before: the deadline (checked per volume,
  bounding every wait for a download) or a transient failure ends the walk
  and drops the downloads in flight; a missing object is nodata and known
  bad. A local source, a one-volume walk (GetFeatureInfo, a single
  `datetime`) and a thread without a multi-thread runtime read each file
  as the walk reaches it, inside the per-file lock. Never
  loop `Pixels::prefetch` over remote volumes outside `walk_volumes`.
  Pinned by `walks_download_volumes_concurrently_at_most_four_at_once`
  (four downloads in flight at once, round after round, each file once),
  `read_ahead_walks_answer_as_the_sequential_walk`,
  `read_ahead_walk_stops_at_the_deadline`,
  `walks_read_ahead_only_their_moments_byte_ranges` and
  `a_batch_answers_unusable_ranges_read_ahead_from_its_own_read`.
- **Concurrent requests share a volume file's download (#1127).** Every
  remote whole-file read of the pixel path, a walk's whole-file read ahead
  and a miss inside the per-file lock alike (`fetch_file_bytes`, on a thread with a
  multi-thread runtime), is a `RemoteRead`: it joins the download of the
  file another request holds, registered by source-qualified cache id in
  `PixelCache` (`join_or_start_read`), or starts one that others join. The
  registry is weak: a read lives while a request holds it, and each holder
  keeps it until the file's moments are decoded, so a request arriving
  meanwhile joins instead of downloading again; the last holder dropping
  it aborts it, and no bytes outlive their holders. A started read
  (`DataStore::start_get_or_refusal`) is bounded by `FetchBudget::Request`
  alone
  and each wait by its own thread's deadline, so one request's deadline
  never cuts off a read another waits on. A read that failed is not
  joined, and a request whose joined read failed reads once more, its own
  read or one started since: the failure is the starter's (503/504), not
  the joiner's, and nothing is marked bad. Pinned by
  `concurrent_cold_walks_download_each_volume_once` (GETs counted at the
  store) and `a_joined_download_that_fails_is_read_again`. Ranged reads
  (`fetch_spans`, a walk's ranged read ahead) are not shared.
- **A request waiting for the per-file lock leaves its runtime running
  (#1200).** `PixelCache::with_file_load` takes a free lock at once. A
  request that finds another's load of the file in flight waits inside
  `block_in_place` on a multi-thread runtime (`off_core`), because that load
  may be downloading the file as a task on the same runtime: requests
  parked on every query-runtime worker left nothing to run the download or
  the deadline timers, and the runtime stalled for good. The wait ends at
  the request deadline with `DeadlineExceeded`: its load never runs and
  nothing is marked bad. The lock's mutex guards a flag, never the load.
  Pinned by `one_volume_walks_waiting_on_a_cold_file_leave_the_runtime_running`
  (more walks than workers), `walks_waiting_on_a_cold_file_stop_at_their_deadline`
  and `file_load_waiter_gives_up_at_its_deadline`.
- **Cold reads by byte range (#1047).** `parse_and_cache` runs
  `layout::probe` on the bytes the scan holds: per moment, a fresh
  `Hdf5File` over a recording storage resolves the dataset and walks
  `iter_chunks` with filters that fail at once (`probe_filters`), so each
  chunk's raw read is recorded and nothing is decompressed. The reads,
  merged within `PLAN_GAP` (64 KiB), are `PolarMoment::spans` (u32, next to
  `PolarVolume::file_len`). A cold miss with no held and no read-ahead
  bytes builds a `ReadPlan` over the moments it needs and fetches only
  those ranges (`fetch_spans`: local reads after a length check; remote
  `DataStore::start_get_ranges_or_refusal` as a task on `shared_read_runtime`,
  else `get_ranges_or_refusal[_on]`, a GET per range, at most ten at once,
  without object_store's 1 MiB merge), then decodes through `SpanStorage`.
  No plan means the whole file: a moment not stored in chunks (contiguous
  or compact, like `testdata/pvol-cold-batch.h5`), more than
  `MAX_PLAN_RANGES` (10) ranges, or more than `MAX_PLAN_FRACTION` (half)
  of the file. A decode that reads outside the fetched ranges
  (`SpanStorage::missed`, logged at WARN) or a file whose length changed
  also reads the whole file; neither is ever bad data. #993 holds: a
  missing object is `Bad`, a deadline or other failure `Abort`, with no
  whole-file retry. A ranged single-moment miss decodes no sibling. Walks
  over several remote volumes read their batches' plans ahead the same way
  (#1261). A cold
  base-sweep DBZH miss reads 0.46 % of the 41.4 MB FMI volume in 7 ranges,
  1.37 % of a 25.5 MB SMHI volume in 4 and 3.9 % of a 1.2 MB DMI volume in
  4. Pinned by `layout::tests`, `cold_miss_reads_only_the_moments_byte_ranges`,
  `ranged_miss_is_classified_as_the_whole_file_read`,
  `misses_without_a_usable_plan_read_the_whole_file`,
  `a_batch_reads_byte_ranges_or_the_whole_file` and, when the uncommitted
  radar fixtures are present, `fixture_volumes_decode_identically_from_their_byte_ranges`,
  which decodes every moment from exactly its recorded reads.
- **Fetched files decode in place (#1261).** Open fetched `Bytes` with
  `reader::open_bytes` (`BytesStorage`), never `Hdf5File::from_bytes`,
  which copies the whole file twice (`to_vec`, then `Arc<[u8]>`).
  hdf5-reader 0.9 has no public zero-copy `StorageBuffer`, so each read
  copies only its range: a metadata parse or a one-moment decode copies
  kilobytes, not 20–40 MB. Pinned by
  `shared_bytes_decode_as_a_copy_and_copy_only_what_is_read`.
- **Decodes keep no hidden copy (#1316).** Open every HDF5 file through
  `reader::open_options` (`open_bytes`, `open_storage`; the layout probe adds
  its filters to it): hdf5-reader's default 64 MiB per-file chunk cache never
  hits, because a decode reads each chunk once and then drops the file.
  Decode through `reader::read_raw_pixels_2d`, never `Dataset::read_array`:
  on a chunked dataset of up to 32 MiB it copies the dataset into its handle,
  and `Hdf5File::dataset` keeps that handle on the file until the file drops,
  so a whole-volume batch held every moment twice. A batch resolves each
  moment through its group (`read_moment_array`), because `Hdf5File::dataset`
  also keeps each chunk index. f64 datasets decode one row of chunks at a
  time into f32 with the same `as f32` cast. `clippy.toml` disallows the
  default-option opens and `read_array`. Pinned by `tests/decode_memory.rs`
  (peak under 1.25× the decoded array) and
  `reader::tests::decodes_as_read_array_did`; the ignored
  `decode_peak_allocation` measures the uncommitted fixtures (a whole FMI
  volume batch: 0.4 MiB on top of 74 MiB of arrays; an OPERA composite:
  27.5 MiB on top of 64 MiB).
- **Cold single-moment misses (#293, #994):** only a map render reads one
  moment at a time. A `Pixels::moment` miss reads the moment's byte ranges
  (previous bullet) or else fetches the source-qualified file once, decodes
  **only the requested moment** on the caller's thread and returns it.
  After a whole-file fetch only, speculation (`sibling_requests`) is the requested quantity
  at the `MAX_SIBLING_SWEEPS` (2) nearest other sweeps — what a viewer
  stepping `ELEVATION` reads next — within one sweep's worth of bytes (the
  requested sweep's moment count × its array at four bytes/sample, at most
  capacity/16); other quantities are not decoded ahead. A fixed-`ELEVATION`
  animation never reads those siblings: two wasted inserts per cold frame
  is the price, watch `pvol_pixel_cache_inserts_total`. It runs off the
  request path (`spawn_sibling_decode`) as `spawn_blocking` on the
  background poll runtime, which `PolarVolumeEngine::poll_loop` registers
  (`set_background_runtime`); before any poll loop starts, nothing is
  decoded ahead. While it runs, the downloaded bytes are registered in
  `PixelCache::held_bytes` (single flight per file, at most
  `MAX_HELD_FILES` files, shared with finished reads) and a miss on that
  file — single
  or batch — decodes from them instead of downloading again; the guard is
  dropped only after the last insert, so a miss that finds no held bytes
  then sees every decoded sibling. Both paths snapshot held bytes BEFORE
  their cache recheck (`load_many` passes its snapshot to the loader). A
  miss on a sibling the background task has not reached yet decodes it
  again on the request thread (bounded: at most two arrays). Per-file locks
  still coalesce concurrent misses. A sibling that fails to decode is
  skipped, never marked bad. Whole-volume speculation (the old capacity/4
  batch) flooded the cache's insert ring and evicted pre-warmed sweeps — do
  not reintroduce it on the request path.
- **A read that fails is not bad data (#993).** `Pixels::moment` is
  `Ok(None)` only for unusable data (missing file/object, HDF5 open or decode
  failure), which `mark_bad` negatively caches and samplers draw as nodata.
  A request deadline (`DeadlineExceeded`) or any other storage failure
  (`ResourceExhausted`, detail logged) is `Err`: never `mark_bad`, never
  nodata. Every sampler propagates it (`?`), so WMS/Maps/Tiles answer 503 and
  the meta-tile / rendered caches store nothing (they cache only `Ok` tiles),
  and EDR walks over volumes stop at the first such error (504/503). A
  missing remote object is told apart through
  `DataStore::get_or_refusal[_on]` and the other `_or_refusal` reads
  (`RangeRefusal::NotFound`), never by matching error strings. A refusal
  (#1046: `Forbidden`, a 401/403; a local
  `PermissionDenied`/`IsADirectory`/`NotADirectory`) is not the data's fault
  either: `Abort(ResourceExhausted)`, never `mark_bad`, and
  `PixelCache::refuse` remembers it for `REFUSAL_RETRY_AFTER` (60 s), so
  reads of the file meanwhile fail at once with no store request or log line
  (`check_refusal`). Pinned by
  `a_refused_volume_fails_at_once_until_the_refusal_expires`.
- **A read the deadline cuts off is finished (#1046).** A started read whose
  wait the request deadline ends (`RemoteRead::wait`, `fetch_spans`,
  `AheadRead::wait`) is handed with the moments the request wanted
  (`Finish`) to `finish_in_background`: a blocking task on the background
  runtime waits for it and decodes them into `PIXEL_CACHE`, a whole file's
  bytes held in `held_bytes` and its read kept joinable until the last
  insert, so a retry joins the download or hits the cache. One per file
  (`claim_finish`), `MAX_FINISHING_READS` (4) at once, nothing without a
  registered runtime; a failed or refused read decodes nothing and marks
  nothing bad. Finished reads are not charged to the PVOL read budget; the
  cap bounds them. Pinned by
  `a_read_the_deadline_cuts_off_is_finished_for_the_retry`,
  `a_retry_joins_the_read_the_deadline_cut_off`,
  `a_ranged_read_the_deadline_cuts_off_is_finished_for_the_retry` and
  `a_batch_read_the_deadline_cuts_off_is_finished_for_the_retry`.
- **Aborted reads are counted (#1046).** `aborted()` counts each read whose
  error becomes the request's (`moment_with`, `batch_failure`, and a
  deadline while waiting for another's file load) by `AbortReason`:
  `pvol_pixel_read_aborts_total{reason}`, plotted on the PVOL pixel cache
  churn panel next to `pvol_pixel_read_failures_total` (nodata reads only).
- Undetect vs nodata: `RawPixels::sample_class` (`src/reader.rs`)
  distinguishes `Value`/`Undetect`/`Masked` — clear air (`undetect`) is a
  measurement, the cone of silence (`nodata`) is not. `voxel_grid_from_volume`
  fills `Undetect` with the finite `NO_ECHO_FLOOR` (−32 dBZ) and leaves
  `Masked` as NaN (#360).

## EDR specifics

- **Cross-sections:** `query_trajectory` returns a CoverageJSON `Section`
  (composite `[t,x,y]` axis + numeric `z` = height above antenna via the
  4/3-Earth beam model). `z` selects sweeps exactly as position/area do
  (`resolve_levels`, `SWEEP_MATCH_TOLERANCE_DEG`; none matching → 400), and
  `section_plan` keeps only the cells whose nearest sweep is selected —
  never the nearest *selected* sweep, and never a ±1° band around `z`
  (#983, EDR 1.2 `/req/edr/z-response` B). Vertical axis is elevation angle
  (`VerticalKind::ElevationAngle`). The per-site view
  declares `TrajectoryShape::CrossSection` (#926): api-edr then accepts a
  2-D `LINESTRING` only, offers the PNG heatmap, and dispatches on the
  blocking pool that `spawn_blocking_pixel_handle` expects. Not the gridded
  engines' along-path `Trajectory`.
- **Coverage floor (#514):** every `Section` carries `coverage_floor` — per
  node, the height of the *effective* lowest surveyed beam (`window ∩` the
  volume's sweep envelope, so a `z`-narrowed request gets the floor of the
  band shown) via `beam_height_at_ground` (the same `ground/cos(el)`
  one-step `height_axis` uses). Raw metres — may dip below 0 near the radar
  and pierce the axis top far out; api-edr clips it in the PNG and emits it
  verbatim as the `meteocore:beamCoverage` domain foreign member in JSON.

## VolumeEngine (3D Tiles) implementation

- Cold 3D point/grid reads batch all missing sweeps of the requested quantity
  through one file fetch and HDF5 open. `PixelCache::load_many` serializes
  same-file batches and rechecks the shared cache before decoding. The render
  retains decoded Arcs so eviction or a disabled cache cannot cause rereads
  inside its sampling loop. Unusable moments keep the known-bad policy; a
  deadline or storage failure fails `volume_moments` (#993), so the voxel-grid
  cache never keeps an empty grid for it. `volume_point_cloud` and
  `resolve_column` propagate a read `Err` too (#1046), so a caller without
  the batch cannot turn a deadline into nodata.


Encoder-side rules live in `crates/ds-3dtiles/CLAUDE.md`; API routes/caching
in `crates/api-3dtiles/CLAUDE.md`.

- `PolarVolumeSiteView` implements
  `read_point_cloud(quantity, time, min_value, reference_time)` →
  `VolumePointCloud` (one point per echo cell at its true ECEF position via
  the 4/3-Earth beam model), `read_voxel_grid(quantity, time, dims,
  reference_time)` → `VoxelGrid` (regular cylindrical grid
  `radius`×`angle`×`height`, NaN = nodata), and `volume_info()` →
  `Arc<VolumeInfo>` (O(1) cached snapshot, #211 — quantities, times, default
  quantity, coverage region).
- Bounds: point cloud ≤ `MAX_POINTS` (8M); voxel grid ≤ `MAX_VOXELS` (32M
  cells).
- Both samplers share `select_entry_and_quantity` and resample via the
  envelope guards of `slant_cell` (the voxel grid's `resolve_column` mirrors
  them guard for guard) — never fabricate data across the
  cone of silence. Unknown quantity ⇒ `InvalidParameter` (→ 400).
- `resolve_volume_time` is `MapEngine::resolve_time`: the volume time both
  samplers read, through the same `select_volume_entry`. The 3D Tiles voxel
  content cache keys on it (`resolve_volume_time_is_the_volume_the_reads_select`).
- `read_point_cloud`/`read_voxel_grid` are sync (blocking HDF5 I/O + long
  CPU loops); the API layer bounds them with its 3D Tiles content pool and
  `spawn_blocking`.
- **`VOXEL_GRID_CACHE`**: `read_voxel_grid` returns `Arc<VoxelGrid>` from a
  global LRU keyed (file, quantity, dims) — isosurface/echo-top/voxels and
  threshold changes share one polar resample
  (`[memory.caches] pvol_voxel_grid`, default 512). The resample resolves each
  `(radius, height)` column once (`ColumnTarget`) instead of per-cell
  lookups. A request waits for another's fill until its deadline (#1399):
  a `CELLS` tile's 3 s can sit behind a 3D Tiles request's 30 s fill. Then
  `DeadlineExceeded`, and the fill lands for later requests
  (`a_wait_for_another_voxel_grid_fill_ends_at_the_deadline`).

## Quantitative voxel validation (#641)

`examples/voxel_validation.rs` compares the production grid against all native
gates of the exact requested quantity. `voxel_diagnostics` contains the offline
range-band comparison and declared beam-support integration model, with
fixture-free regression tests. See [method and measured baseline](../../docs/odim-voxel-validation.md).
The beam width is the one the file states or the one given to it as an
assumption; its VIL-like integrals are not ground truth.
Nearest sampling can miss peaks and extend echoes vertically; larger grids do
not guarantee monotonic improvement. This baseline does not enable #642.

## Storm cells (#367)

- `ds_core::cells` segments a `VoxelGrid` into `StormCell`s on the
  **column-maximum 2-D projection**: mask = any voxel in the
  `(radius, azimuth)` column ≥ threshold (default 35 dBZ); one-cell
  morphological closing bridges speckle gaps; 4-neighbour connected
  components; the azimuth seam wraps. This is the TITAN-style operational
  convention — footprints never nest or overlap, and vertically-split echo
  is ONE cell. (Full-3-D CC rendered as nested-ring spaghetti — rejected.)
- Attributes come from the 3-D member voxels (max dBZ, linear-Z centroid,
  echo top/base, volume, area, column-max VIL with 56 dBZ hail cap) + a
  deterministic CCW footprint ring. `track_cells` matches centroids across
  scans (gated greedy with constant-velocity prediction; `Track.motion_ms
  (u,v)` seeds future motion products).
- Generic surface: `VolumeEngine::read_cells(CellQuery)` (default impl over
  `read_voxel_grid`; window clamped to `MAX_TRACK_SCANS`; an empty target
  scan is a valid empty result, NOT 404). The PVOL view overrides it with
  the byte-bounded per-volume `CELL_SET_CACHE` (`[memory.caches] pvol_cell_set`,
  default 64; volumes are immutable ⇒ never stale) and gates to dBZ-unit
  quantities (VIL/linear-Z is reflectivity physics → else 400).
- **A cold `CELLS` window (#1155).** A tile segments the scan it draws and
  the `CELLS_TRACK_SCANS` (6) behind it: seven whole volumes, each a GET,
  an HDF5 decode of every reflectivity sweep (most of the ~50 ms CPU), a
  voxel grid and a segmentation. `cell_product` claims each volume's
  `CELL_SET_CACHE` fill with a zero-timeout probe and builds only volumes
  no other caller is building, so a viewport's tiles build a cold window in
  parallel, one GET per volume; built in turn, seven 0.5 s GETs outlast the
  3 s render deadline. It waits for the rest through
  `ds_executor::wait_without_slot`, so a waiting tile holds no render slot.
  A claim a failed builder hands over is let go before that wait for a
  slot and re-probed: never hold a fill claim while queueing for a slot.
  The poll loop builds cell sets ahead of the tiles, on the background
  runtime: a downloaded volume newer than the site's newest from the bytes
  in hand (`warm_from_bytes`, no second GET), and the newest windows newest
  volume first, at most `MAX_WARMS_PER_POLL` (32) per poll and once as the
  loop starts (`warm_windows`, four downloads at a time, a volume claimed
  only after its download so no tile waits on a download without a
  deadline). Warm builds decode into memory of their own
  (`voxel_grid_from_bytes`), never `PIXEL_CACHE` or `VOXEL_GRID_CACHE`
  (#992), key entries as tiles do (`layer_query`, `cell_set_key`), and count
  no hit or miss. Pinned by `tests/cells_viewport.rs` and the warm-up tests
  in `cells::tests`.
- **WMS/Maps/Tiles `CELLS` layer:** each reflectivity-capable site
  advertises a derived `CELLS` parameter (`engine_odim::cells::
  CELLS_PARAMETER`; appended to `SiteMeta.parameters` only — never an EDR
  quantity or 3D Tiles quantity) rendering footprint outlines + centroid
  markers (at the cell's max dBZ) + track trails into the `RasterTile` via
  `ds_core::raster_paint::Canvas` (Bresenham + Liang–Barsky clip,
  value-space pre-colorize). Vertices are projected per-VERTEX via
  `OutputCrs::world_to_fraction` — never per pixel (#203).
- **Trails** are drawn only for cells present in the *rendered* scan (a
  trail must terminate at a visible outline; drawing every windowed track
  painted orphan lines). Trails paint at the reserved `CELLS_TRACK_SENTINEL`
  value, which `ds_render::OverlayColorMap` (wrapping whatever colormap
  CELLS resolves to) renders as the neutral `CELLS_TRACK_COLOR` (dark grey)
  so trails stay visually distinct from dBZ-coloured outlines. The view
  states both in `MapEngine::layer_overlay` (#410), which the server reads.
- Styling: outlines inherit the collection colormap (dBZ) or an explicit
  `[[wms.parameters]] name = "CELLS"`. `time` selects the scan (TIME
  animation works); `z` is ignored. 3D Tiles `representation=cells` +
  Features output are follow-ups of #367.
- Queryable by its features (#1100): `layer_shows_values` is `false` for
  `CELLS` and `layer_picks_features` is `true`. WMS GetFeatureInfo calls
  `pick_features` → `pick_cells`: the target scan's cell whose outline holds
  the pixel centre, from `cell_product(&layer_query(..), None)`, the tiles'
  product and cache, with no `spawn_blocking` handle since it runs on the
  query runtime. It serves what the per-site product has, never the
  nowcast's severity or significance. Every moment layer is queryable by
  value.

## File discovery

- COMP filenames go through the shared
  `ds_storage::discovery::FilenameMatcher` (#817), built by `build_matcher`
  in `src/engine.rs` from `filename_template` or `filename_pattern` +
  `timestamp_format`, and shared with engine-geotiff — never re-implement
  it here. A template is anchored `^…$`, so `.tmp`/`.part` partial uploads
  never match; an explicit pattern is used as written and logged at WARN
  when unanchored.
- COMP `scan_local_directory` / `scan_remote` are thin wrappers over the
  shared catalog scan, `ds_storage::discovery::{scan_local, scan_remote}`
  (#817): prefixes listed concurrently (at most `MAX_CONCURRENT_LISTS`),
  window, one entry per timestamp (greatest key or path wins, logged), cap.
  The local scan follows symlinks to files (`Symlinks::Follow`). The engine
  keeps only its error policy: no file listed and a prefix failing is an
  error, some failing is a WARN, and the replaced catalog's entries below a
  failed prefix stay (`held`, #1613): a failed or refused LIST says nothing
  of them. The volume scan does the same (`keep_unlisted`).
- COMP `discovery = "template"` (#287) runs the shared
  `ds_storage::discovery::TemplateProber` (#1067), configured by
  `template_prober` in `src/engine.rs`: `Schedule::Cadence` of
  `cadence_secs`, `max_files` as `max_slots`, at most `MAX_TEMPLATE_SLOTS`
  HEADs per poll, `Settling::OnSight` and `immutable`, so a found composite
  is catalogued at once and never HEADed again, and objects over
  `MAX_REMOTE_FILE_SIZE` are skipped. `Source::TemplateHttp` keeps the
  prober, and with it what it found, between polls. Never re-implement the
  probing here.
- PVOL `enumerate_remote` uses no template: `parse_key_timestamp` reads the
  basename's first 12-digit run, only as a pre-fetch window filter. It lists
  through the shared bounded-concurrent `discovery::list_prefixes`, never a
  `list` per prefix in a loop, but not the matcher scan: many sites share a
  timestamp, so dedup and cap would drop volumes. Its bootstrap
  newest-per-stream reduction stays here.
- Both PVOL enumerations (`enumerate_local`, `enumerate_remote`) keep a
  basename only when `is_volume_name` accepts it: `.h5`, and not a
  temporary name (`ds_core::temp_files`), so a volume written as `.name.h5`
  is never HDF5-parsed truncated (#1009). `enumerate_remote`'s LIST is
  recursive, so it also skips a key in a hidden folder below its prefix
  (`temp_files::in_hidden_folder`, #1029: rsync `--delay-updates` stages
  files under their final names in `.~tmp~/`); `enumerate_local` never
  descends. The COMP scans get the hidden-name and, remote, hidden-folder
  skips from the shared catalog scan and pass
  `temp_files::partial_exclude_patterns()` as `ScanSpec.exclude`: COMP has
  no `exclude_patterns` setting, and an unanchored explicit pattern matches
  inside `….h5.part`.

## Retention & fixtures

- `[odim] max_files` (default unbounded) / `time_window` bound retained
  volumes per site; these set the 3D Tiles animation frame count. Operators
  should bound unbounded sources.
- **`max_files` counts catalog entries, one per file.** #573's grouping has
  not shipped, so a radar splitting a volume over per-sweep files keeps
  fewer volumes than `max_files`. Ties on time rank by file id
  (`derive_catalog`), so the cap's cut does not depend on read order.
- **A volume left out is read once (#1398).** The catalog drops volumes after
  reading them, since a volume's site and time are in the file, and the parse
  cache holds exactly the catalog's. So `ParseCache::left_out` remembers the
  site, time and version of each volume `max_files`, `time_window`,
  `max_sites` or `nod_key_pattern` left out,
  about 300 B per file, counted in `catalog_bytes`. `list_and_build` leaves
  those files unread and, after reading the others, re-ranks them against
  what it holds (`back_in_catalog`). One ranking among its site's newest
  `max_files`, inside the window, is read in that same scan, and if it no
  longer parses the next one follows, so a scan builds what a scan
  remembering nothing builds (`ScanRig::scan` asserts this).
- **What the memory answers to.** A file whose listing no longer matches the
  version it was read as (`LeftOut::is_still` over `PolarVolume::version`:
  size, modification time, ETag; local files from the `stat` that tells them
  from a directory) is read again, so a source reusing fixed names does not
  freeze. A kept file is held to the same test (#294, next bullet).
  A file no longer listed is forgotten, so memory follows the listing, unless
  a prefix failed to list (`Listing::unlisted`): an entry is only consulted
  through a listed file, so a stale one is harmless, and a clean listing
  forgets it. The catalog's own volumes below the failed prefix stay served,
  with their parse-cache entries, so none is read again (#1613).
- **A file rewritten in place is read again by the next scan (#294).**
  - `build_catalog` takes a cached parse only while its `PolarVolume::version`
    matches the listing. A rewrite that cannot be read or parsed yet (listed
    half written) leaves the volume held in the catalog, and each scan tries
    again.
  - `pixel_cache_id(source, file_id, version)` names the version, so the
    pixel, voxel-grid and cell-set caches, the known-bad and refused marks
    and the shared downloads of the old file never answer for the new one;
    the old entries age out. Always pass the volume's own `version`, never a
    listing's: `ObjectVersion::matches` ignores a field one side lacks, an id
    does not. It holds nothing of this process, so an unchanged file keeps
    its id over a reload, and `prewarm_floor` weighs entries with it.
  - `PolarVolume::revision` is 0 for a file as first read, else a hash of the
    version that replaced it (kept in `LeftOut` for a volume that returns).
    `content_version_for` returns it for the frame drawn, for `CELLS` folded
    over `cells::layer_window`; `VolumeInfo::revisions` carries it to 3D
    Tiles. So a source that never rewrites a file keeps `immutable` answers,
    and only rewritten frames get a new key and a short `Cache-Control`.
- **A remembered file's failed remote read ends the passes (Critical Rule
  9).** No further left-out volume is read in that scan, and the rest stay
  remembered, the one that failed too. Walking the memory a few files per pass
  takes a batch's time for each, where a scan reading everything fetches twelve
  at a time: up to 12× slower on a failing store. With every GET failing, a scan
  reads no more files than that one, in at most one batch more. The price: a
  refused remembered file costs its radar a slot until it reads or leaves the
  listing (or, on an active radar, new volumes fill the slot), while other
  radars stay whole, their files being read in the same pass. Each scan logs it
  and counts `read_failed`. A new file's failed read ends nothing: an object
  refused for one radar must not keep a quiet radar's volumes out for good. A
  local read that fails moves on to the next file, staying remembered: local
  reads are one at a time either way.
- A file that fails to parse, or has no usable `NOD`, is not remembered: every
  scan reads it again, and one with no usable `NOD` counts as `parsed` each
  time.
- **Why not rank file names before fetching.** A name's stamp may not be the
  volume's time, `stream_key` is not a site (a site can have many streams,
  several sites one), ORD's `{nod}@{stamp}@…` names carry no 12-digit run at
  all, and a corrupt newest file would cost the site a volume. So only the
  `time_window` pre-filter and the bootstrap scan trust names. The price: the
  first poll after a start still reads every listed volume once, and
  pre-warms it.
- Local test fixture: `testdata/radar-fmi-pvol/` (fivih = Vihti). Several
  radar fixtures are large and intentionally NOT committed — tests skip with
  an eprintln when a fixture is absent. The committed polar volume is
  `testdata/pvol-cold-batch.h5` (contiguous, so it has no byte-range plan),
  pinned end to end by `reads_the_committed_pvol_fixture`. The committed
  float32 composite is `testdata/odim-f32-composite.h5` (#393,
  `make_odim_f32_composite.py`; no producer we read ships float32), pinned by
  `a_float32_composite_decodes_as_stored`.

## Startup errors (#190)

COMP/PVOL constructors still report scan/configuration errors; poll failures
still preserve the last good catalog. The server retries failed remote startup
construction with backoff and registers per-site APIs for every site a poll
adds to a PVOL catalog, local or remote (#1462). This recovery reuses accepted
configuration and existing healthy engines; it does not turn scan errors into
empty catalogs. A local `data_path` that is missing still fails the load: an
empty directory is a `Degraded` source whose poll keeps scanning, a missing one
a configuration error.

## Grid caps

`reader::grid_shape` checks a data array's dataspace before any decode, in
`read_composite`, PVOL `read_moment` at scan, and `read_raw_pixels_2d`.
Each axis must be at most `MAX_GRID_DIM` (100 000), the array at most
`MAX_GRID_CELLS` (100 M) cells and `MAX_DECODED_BYTES` (512 MiB) at its
stored element size, else `ReadError::GridTooLarge`. `/where/xsize` and
`ysize`, when present, must equal the dataspace's shape.
