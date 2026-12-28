# engine-satellite — geostationary satellite imagery

Read the root CLAUDE.md. Epic #819 holds the plan, the provider survey
(GOES, Himawari, GK2A, MTG, GMGSI) and the licensing decisions.

## Load-bearing rules

- **One collection = one satellite + sector; one parameter = one product**
  with its own time axis. `parameter_times` and `resolve_parameter_time`
  MUST go through `SatelliteEngine::select`, the same selection
  `get_raster_tile` renders with (latest scan at or before, first when
  earlier, newest for `None`). Drift reintroduces the #507 cache poisoning.
  Before a product's first scan, `select` is `None` and the render is an
  empty tile, not an error, so `resolve_parameter_time` must stay `None`
  too. Falling back to the requested time, as the error-rendering engines
  do, keyed a reload's backfill-window empties on a scan that landed
  minutes later, and the meta-tile cache served that frame blank.
  `RasterInfo.times` is the union over products.
- **Scan time = scan start truncated to the minute** (`naming.rs`). A
  full-disk scan starts ~20 s past its ten-minute slot; keying on the
  second would make a nominal `TIME=…T19:00:00Z` snap to 18:50.
- **Storage type ≠ value signedness.** GOES-R CMI is stored `short` with
  `_Unsigned = "true"`. Read blocks with the *storage* type (hdf5-reader 0.9
  rejects a signedness mismatch), carry values as `u16` bit patterns, and
  interpret them per `_Unsigned`. `_FillValue`/`valid_range` are in the
  storage type: a `short` fill of −1 is `0xFFFF` (`frame.rs` `as_raw`).
- **Reads go by blocks** (`Frame::{locate, read_block, blocks_in}`): a
  rectangle of `block_rows` × `block_cols` pixels, row-major, clipped at
  the grid's edges. A single file's block is one chunk over (y, x)
  (`Dataset::chunks()`, via hdf5-reader on the same in-memory storage as
  netcdf-reader, so no second copy), so a block read inflates each chunk
  once. A GOES-R chunk spans the full width, so its block is a strip;
  GMGSI's is 793 × 1322, a quarter of the width; GK2A's 1375 × 1375. The
  reader's own chunk cache is off because decoded blocks are cached in
  `cache::STRIPS`, which keeps its phase-2 name, env var and metric family.
- **Sizes a file states are checked before they are allocated (#1614).**
  `frame::block_shape` runs before the coordinates are read: a chunk as
  stated (leading dimensions included), a tile or an axis over
  `MAX_BLOCK_PIXELS` (16 Mi), or a grid over `MAX_GRID_PIXELS` (1 Gi),
  fails the scan; an unchunked field's strips take fewer rows where 24
  would not fit. GMGSI's 15 M-value lat/lon chunks are the largest read.
  Fixtures: `testdata/satellite-oversized/`.
- **No request-time S3 in the steady state: the window stays in memory.**
  The poll loop downloads each new scan whole into `cache::FRAMES`, which
  every satellite collection shares (`[memory.caches] satellite_frame`).
  Production 2026-09-29: scans were never removed when they left the
  window, the cache filled with dead scans, and its LRU evicted in-window
  scans nobody had read yet. A 12-frame Himawari animation then refetched
  10 scans of 88 tiles each inside the render deadline, and all 10 were 503.
  - Each poll sweeps out of `FRAMES` its own scans the new catalog does not
    hold, before ingesting new ones: those that left the window, and any a
    request fetched again from an older snapshot. Their decoded blocks
    leave `STRIPS` by key (the frame's block count). Blocks of a scan
    already evicted age out.
  - `FrameKey.engine` is the engine instance, not the collection. A
    rebuilt engine and a rejected reload's candidate carry the same
    collection id. `Drop` releases the instance's scans, blocks and window
    record. A reused engine (unchanged config, #574) is not dropped, so a
    reload keeps its scans.
  - After ingest, `keep_resident` downloads again the in-window scans the
    cache evicted, newest first, with what `MAX_INGEST_PER_POLL` left for
    the product. It does so only while every live engine's window
    (`cache::windows`) fits the capacity. Past that, each download would
    evict another in-window scan and the polls would download in a loop:
    it fills free room only. Each poll publishes its window as the frame
    cache's demand (`ds_cache::plan::DemandSlot`, #1309), and the plan
    logs one WARN when the windows first exceed the cache, naming every
    collection's window, not one per poll. `FRAMES` is one shard so that
    "fits" is exact: `quick_cache` otherwise gives each shard an equal
    slice of the budget.
  - The re-download claims the fill guard untracked: it counts in
    `satellite_frame_reingests_total`, and cache misses stay request-time
    downloads. `/metrics` also has `satellite_frame_window_bytes` and
    `satellite_frame_window_resident_bytes` per collection.
  - A scan still evicted is fetched again by `Source::fetch` →
    `DataStore::get_with_budget`, from a render job (blocking worker) or an
    EDR query (async request worker). That bridge serves both — the
    plain-Zarr exception to Critical Rule 7 — where an explicit `get_on`
    handle panics on the async worker. ISatSS tiles come
    `get_many_with_budget`-concurrently.
  - A request waits for another's download of the scan, a request's or
    the poll's re-download, until its deadline (`frame`,
    `get_or_insert_with_until`, #1399): a 3 s render no longer sits out a
    30 s fetch. Then `DeadlineExceeded` (503/504), and the download lands
    for later requests. No download starts past the deadline
    (`a_render_waits_for_another_download_no_longer_than_its_deadline`).
  - **Fetch budgets (#1011).** Only the poll's ingest of a new scan
    (`source::Reader::Ingest`) uses `FetchBudget::Background` (120 s per
    file) and reads as background work (`for_background()`, at most half
    a bucket's permits, #1530): no request can wait on a
    scan the catalog does not hold yet, and 30 s left object_store's retry
    of a stalled 24–30 MB body no time to run, skipping the scan until the
    next poll. The poll's re-download keeps `FetchBudget::Request`: it holds
    the scan's single-flight fill, which a request may be waiting on. So do
    the request-time fetches.
    - `src/budget_tests.rs` pins each fetch budget and the ingest bound over
    `ds_storage::test_util::StalledBody` on a paused clock (#1055).
  - **Read budget (#1614, `src/read_budget.rs`).** Every download of a
    scan reserves twice its listed size (`Held::read_bytes`, plus
    `mercator::GMGSI_ARRAY_BYTES` for GMGSI) from
    `[memory.caches] satellite_read` until it is decoded. A request's
    refetch reserves inside the single-flight fill, before the fetch, and
    is `ResourceExhausted` (503) without room. The polls take the
    background half: `ingest` waits up to 10 s for it (`background_wait`,
    which hands the worker over) and then leaves the scan to the next poll;
    `reingest` never waits, and asks before it claims the fill. A scan
    larger than that half reserves all of it, never more: refused for its
    size, it would never be served.
  - `tests/refetch.rs` runs both call sites with zero-size caches (`0` also
    turns re-downloading off). `tests/window_capacity.rs`, on a 1 MB cache,
    pins the thrash guard, its single demand WARN, none on later polls, and
    the recovery; `lib.rs` tests pin the sweep, the re-download and
    instance-scoped keys.
- **Downloads are capped per poll** (`MAX_INGEST_PER_POLL` per product: new
  scans first, newest first, then re-downloads): bootstrapping a window
  spreads over polls (Critical Rule 9). No ingest starts once the poll has
  spent `INGEST_BUDGET` (120 s) ingesting; one that started runs to its end,
  the rest wait for the next poll and keep their share of the cap (#1055).
  It reads `tokio::time::Instant`, so a paused-clock test moves it.
- **No footprint guard.** `Crs::Geostationary::forward` is NaN behind the
  Earth, so no coarse projection cell can alias far-away output onto the
  disk; `ProjectionGrid` refines cells on the limb (#821). The collection
  extent is the seam-aware union of product extents (`union_extent`).
- **Extents may cross the antimeridian** (GOES-West, Himawari, GK2A):
  `spatial_extent` is `west > east` then. Requests reach the engine with
  longitudes past ±180° (a WMS client wrapping the world): the
  geostationary forward is periodic in longitude, so they need no
  normalising. `tests/antimeridian.rs` pins renders and EDR positions
  either side of the seam on a real GOES-18 crop. The API edges handle the
  wrapped extent: WMS CRS:84 `BoundingBox` and Tiles limits span every
  longitude. OGC API Maps takes a west > east `bbox` across the antimeridian (#828).
- **A scan may be many files.** Himawari ISatSS (`provider = "isatss"`)
  publishes a full disk as 88 tiles of 550 × 550 in the scan's own
  ten-minute directory (`AHI-L2-FLDK-ISatSS/%Y/%m/%d/%H%M/`).
  - `Source::list` groups a scan's tiles, keeping the newest copy of each
    tile. `Source::fetch` downloads them `get_many`-concurrently
    (Critical Rule 9).
  - `Frame::open` places the tiles on one lattice from their CF x/y
    coordinates, which are absolute packed grid indices. Block = tile, and a
    lattice cell without a tile reads as missing.
  - `tiled_scan_ready` holds a scan back while its tiles may still be
    arriving.
  - A bucket lists only the slots not yet ingested, and at most 6 h of them.
    A slot directory holds every band, so one poll lists each prefix once
    for all products (`source::Listings`).
  - A tile with corrupt coordinates fails its scan: the lattice is capped
    at `MAX_MOSAIC_PIXELS` per axis and `MAX_MOSAIC_CELLS` before anything
    is allocated.
- **ISatSS quirks.** The geostationary mapping writes `semi_major` and
  `semi_minor` (aliased in `Part::open`; `ds_core::cf` stays strictly CF).
  The field has no `_FillValue` or `valid_range`: far space is packed
  −1076 ≈ 0 K (`valid_fallback` = packed ≥ 0). Space next to the limb
  carries an unmasked stray-light halo (~110–170 K).
  - Map and EDR reads only land on the disk, but an overview cell
    straddling the limb would keep an off-disk centre, so `mask_off_disk`
    blanks those cells. It costs two bisections per row.
  - A limb crop's warm values can lie wholly off the ellipsoid: that is the
    atmosphere a grazing line of sight crosses.
- **GK2A AMI L1B is not CF** (`provider = "gk2a"`, `Format::AmiL1b`,
  `ami.rs`). One file per channel and ten-minute scan,
  `AMI/L1B/FD/%Y%m/%d/%H/gk2a_ami_le1b_ir105_fd020ge_<%Y%m%d%H%M>.nc`,
  keyed on the nominal slot in its name (the scan starts ~30 s later).
  - Navigation is CGMS (`GeoTransform::from_cgms`): columns and lines
    numbered from 1, angles `(n − OFF) · 2¹⁶ / FAC` degrees, PROJ sweep y
    (KMA's navigation code is the CGMS formulas; sweep x is 0.18° off).
    `sub_longitude` is radians; `nominal_satellite_height` is from the
    Earth's centre (subtract `earth_equatorial_radius`). KMA stores `lfac`
    negated on a north-up image, so orientation comes from the
    `image_upperleft_*`/`image_lowerright_*` scan angles, and the grid must
    put its corner pixel centres on them (a 0-based numbering is a pixel
    off).
  - Values are 16-bit words: a quality flag in the top 2 bits (only 0,
    good, is served; space is 0x8000) and the count in the low
    `number_of_valid_bits_per_pixel`. Blocks map words to centi-kelvin
    through a table built per scan from the file's own coefficients
    (`ami::Counts`, 8192 entries), and decode through the ordinary linear
    packing (×0.01).
  - Brightness temperature needs the channel's central wavenumber, which
    the files do not carry (`channel_center_wavelength` "10.5" is the
    name, 1.2–1.65 K too cold). `ami::CHANNELS` has IR105 only, with its
    provenance; `ds_core::config::GK2A_BANDS` refuses the other bands at
    load. Do not add a channel without a first-hand source for its
    wavenumber.
- **Overview**: a render whose source window spans ≥ `OVERVIEW_FACTOR`
  (4) source pixels per output pixel samples the ingest-time overview
  instead of decoding strips. A full-disk decode is ~160 ms.
- **GMGSI is a global spherical-Mercator mosaic** (`provider = "gmgsi"`,
  NOAA's hourly Global Mosaic of Geostationary Satellite Imagery).
  - The file has no `grid_mapping`, only 2-D `lat`/`lon` arrays.
    `mercator::from_lat_lon` recognises the grid from them at ingest:
    separable (checked on the first and last rows and columns), longitude
    linear in the column, latitude linear in the row in Mercator northing
    (`ds_core::web_mercator`), all to 0.01 px, rows north to south, and
    columns spanning 360° to within a pixel. Anything else fails the scan.
    No pixel's lat/lon is ever looked up at render time (Critical Rule 5).
  - Each array is one deflated chunk of 15 M floats. Reading its first and
    last rows or columns still inflates the whole chunk: ~55 ms and a
    ~120 MB transient per array. A whole scan ingests in ~240 ms (release).
  - The CRS is `Crs::WebMercator` (EPSG:3857, via `ds_core::web_mercator`
    only), `RasterInfo.native_crs` `"EPSG:3857"`.
  - The grid starts at 179.99962°E and its x runs on past 180° unwrapped.
    Columns wrap modulo `Frame::col_period`, 4999.378 columns per 360°:
    8016 m square pixels on the 3857 sphere, 0.072009°, not 0.072°. The 4999
    columns fall 0.38 px short of a turn (NOAA cut the 5000th with
    `ncks -d xc,0,4998`). `Frame::pixel` reads that sliver as the nearer edge
    column: nearest-neighbour across the seam, so the seam renders
    continuously. The overview resolves a position on the full grid too,
    then reads the cell holding that pixel: its 1250 cells span 5000
    pixels, past the turn, so resolved at its own scale the sliver's
    eastern half would read the last cell (#906 review). Off the seam, the
    overview's own extent bounds it: the outer slice of its last row, or of
    its last column on an axis that does not wrap, reads that cell.
  - Every column lookup in a render or an EDR query goes through
    `Frame::pixel`, and every bbox → pixel window through `Frame::windows`
    (two windows across the seam). `ProjectionGrid::build_2d_periodic` gets
    the level's period (`render::CoordinateMaps::onto` for renders), so
    cells across the seam or a projected output's longitude cut (EPSG:3035
    along 170°W) interpolate correctly.
    `tests/gmgsi.rs` pins the seam (170°E → 170°W), wrapped world copies and
    that cut against the file's own lat/lon.
  - **Values are 8-bit display counts, not Kelvin**, despite
    `units = "K"`: `long_name` "0-255 Brightness Temperature", range 3–255,
    cold/moist high. Serve them with unit `"1"` and a grey palette, never as
    an input to physical composites.
  - They are stored `float`: `Stored::FloatCounts` carries each as its
    whole `u16`, the fill and NaN as `FLOAT_MISSING`. A value that is not a
    whole count fails its block, and so the scan: the overview reads every
    block at ingest.
  - The field is `data(time, yc, xc)`. Leading dimensions of size 1 are
    read at index 0.
  - Products `LW`, `SW`, `WV`, `VIS` (`GMGSI_<product>/%Y/%m/%d/%H/`, files
    `GLOBCOMP{LIR,SIR,WV,VIS}_v3r0_blend_s%Y%m%d%H%M%S<tenths>_…nc`); `band`
    is refused. `GMGSI_SSR` stopped in 2025 and names its files otherwise.
    Hourly, ~7.4 MB (WV ~3.4, VIS ~8.9), published ~35–45 min after the
    hour, so a bucket window must reach back past the latest published hour
    (the example uses `-PT3H`).
- **Multi-band renders** (`get_raster_tiles`, for RGB composites) live in
  `render.rs` next to the single-band path, and share `render_scan` with it.
  - Every band comes from the scan `time` names exactly, with no per-band
    snapping. A band without that scan fails with `InvalidParameter`. For
    `None`, the latest scan every band has is used, and every tile is
    empty when they share none.
  - `resolve_parameters_time` and the `None` case both go through
    `select_common`: `select`'s rule over the shared scans, via
    `ds_core::map_engine::select_common_time`.
  - `CoordinateMaps` builds one `ProjectionGrid` per distinct sampled grid,
    full resolution or overview, compared field by field with its column
    period (a global grid's). Bands of one resolution share it. `render::tests` counts the builds.
  - Renders never go through `ds_core::resample::SourceGrid` (#1172): it
    interpolates bilinearly over a whole decoded `&[f32]` field. A scan
    renders nearest-neighbour from blocks read on demand (`PixelReader`), and
    a full disk decoded whole would be 118 MB per render.
  - Frames and blocks go through `frame()` and `PixelReader` exactly as in
    a single-band render, so the refetch rules above hold unchanged.
- **RGB composites are layers, not parameters** (`[[satellite.composites]]`,
  decision of 2026-09-29 on #819).
  - `MapEngine::composites` returns the `CompositeDef`s built at
    construction. Their names are not in `RasterInfo.parameters` or EDR's
    parameters: the parameter layers stay the products.
  - A composite's time axis, `parameter_times(<composite>)`, is the scans
    every band has: `Catalog::composite_times`, intersected by
    `shared_times` in `Catalog::build`. Every poll rebuilds the snapshot, so
    the axis follows ingest and eviction, and a call only clones an `Arc`.
  - `resolve_parameter_time(Some(<composite>))` is `select_common` over its
    bands, the call `resolve_parameters_time` and `render_bands` make. Do
    not resolve it from the advertised axis instead: one helper cannot
    drift (#507).
  - A composite name given where a band is expected (`get_raster_tile`,
    `get_raster_tiles`, EDR) is `InvalidParameter` naming its bands
    (`not_a_band`). The API layer renders one by passing
    `CompositeDef::parameters()` to `get_raster_tiles` and composing the
    tiles with `ds_render::CompositeSpec::from(&def)`, whose planes follow
    that order. WMS, Maps and Tiles do exactly that, keyed on
    `resolve_parameter_time(Some(<composite>))`. WMS GetFeatureInfo reads
    each band with one EDR position query at that same scan (#1100).
- **Built-in recipes resolve in ds-core, through one path.**
  `recipe = "airmass"` / `"night_microphysics"` stands for the red, green
  and blue channels written out.
  - `ds_core::config::satellite_composite_def` builds every `CompositeDef`,
    written out or from a recipe. `validate_satellite` checks what it builds
    and `SatelliteEngine::new` serves it, so a recipe and its channels
    spelled out give equal layers (`tests/composites.rs`).
  - The coefficients live only in `ds_core::satellite_recipes`, one entry
    per recipe and instrument, with the satpy files and agency quick guides
    cited there. The provider picks the instrument: `goes-r` is ABI,
    `isatss` AHI. Any other provider is refused, so GMGSI, whose values are
    8-bit counts, must stay unmapped.
  - Each band comes from the one product whose `band` is that number. The
    load fails, naming the bands, if a band is missing, held by two
    products, or declared in a unit other than `K` (an L1b radiance).
  - satpy's AHI recipes read band 14 (11.2 µm) where ABI reads band 13, and
    its AHI Night Microphysics keeps EUMETSAT's SEVIRI ranges. JMA's own
    Himawari guides differ from both; the table follows satpy.

## Config

`[satellite]`: `provider = "goes-r" | "isatss" | "gmgsi" | "gk2a"`,
`data_path` (a mirror, listed recursively; a file in a hidden folder below
it, such as rsync `--delay-updates`' `.~tmp~/`, is never a scan, and the
same holds below a bucket prefix: `Source::list`, #1029) XOR
`endpoint`+`bucket`, `time_window` (required for a bucket: ≤ 24 h of GOES-R,
GMGSI or GK2A hourly prefixes, ≤ 6 h of ISatSS ten-minute scan directories;
`Naming::validate_window`), `poll_interval_secs`, and `[[satellite.products]]` with `parameter`, `title`,
`unit` (declared: styles resolve at load, before any scan), `product`,
`band` (required for ISatSS, whose `product` is the sector, `HFD`; refused
for GMGSI, whose `product` is the mosaic, `ds_core::config::GMGSI_PRODUCTS`),
`variable` (`data` for GMGSI). GK2A takes `product = "FD"`, `band = 13` and
`variable = "image_pixel_values"`. `[[satellite.composites]]` with `name`
(`^[a-z0-9_]+$`, not a product parameter), `title`, and either `recipe` or
`red`, `green`, `blue`, never both. A channel is `{ parameter, minus, min,
max, gamma }`: `minus` makes a band difference, `min > max` inverts,
`gamma` defaults to 1. `parameter` and `minus` name product parameters. A
`recipe` (`airmass`, `night_microphysics`) finds its bands by the products'
`band` numbers; recipes exist for ABI (goes-r) and AHI (isatss) only, so
GMGSI's counts are refused. `title` defaults to the recipe's title, else
the name. Unknown keys in a composite are a load error. Validation:
`ds_core::config::validate_satellite`. `collections.d/goes19-fd-rgb.toml`
is the runnable recipe example.

## Bandwidth

Each scan is downloaded whole: GOES-19 band 13 ~24 MB, cloud top temperature
~30 MB per 10 minutes, Himawari-9 band 13 ~26 MB in 88 tiles, GK2A IR105
~35 MB, a GMGSI mosaic ~7.4 MB per hour; startup ingests the whole window.
A recipe multiplies it: `goes19-fd-rgb`'s six bands are ~135 MB per scan,
~810 MB an hour, and hold ~157 MB per scan in `[memory.caches] satellite_frame`,
which every satellite collection shares. Size that cache above the windows
of all satellite collections together: in production, `goes19-fd` and
`goes18-fd` (C13 + ACHT) and `himawari9-fd` at `-PT2H` hold ~1.6 GB. The
user is often
on a metered connection — never run a bucket-backed collection for tests
without asking; use the local fixtures.

## Fixtures

`testdata/goes19-abi/OR_ABI-L2-{CMIPF-M6C13,ACHTF-M6}_G19_s20262681900199_*.nc`:
real GOES-19 scans cropped to 240×320 (C13 across the NE limb, ACHT from the
disk interior) with the original packed integers, chunking and compression;
the global `meteocore_fixture` attribute records each crop. Tests copy them
into a nested temp directory (local discovery lists recursively).
`testdata/goes18-abi/…_G18_s20262701850224_*.nc`: a GOES-18 C13 crop
straddling 180° at 11–16°N (`lon_0` −137.0, read from the file).
`testdata/gk2a-ami/`: a real GK2A IR105 full disk cropped to 96 × 160
straddling 180° at 14–16°N (original count words, navigation rewritten
for the window; its README and the `meteocore_fixture` attribute have the
crop). `tests/gk2a.rs` pins pixel centres to `cs2cs` and temperatures to
an independent Python calibration.
`testdata/himawari9-isatss/`: three real Himawari-9 band 13 tiles of one
scan, cropped to 64 × 64 around a lattice corner on the NW limb whose fourth
cell has no tile (its README has the layout).
`testdata/gmgsi/`: a real GMGSI longwave-IR mosaic decimated to every 50th
row and 49th column (60 × 102), still a global Mercator grid with a seam
sliver, plus the CDL it is built from (its README has the details).

## EDR

Position, area and radius (radius via area). GMGSI serves its display
counts with unit `"1"`, like any product. A response's time axis is the
union of the selected products' scans, null where a product has none. An
instant is only a scan at exactly that time, per product
(`/req/core/datetime-response` A, #967), never `select`'s snapping, which
stays the renders' and their cache keys'; no scan at all is a 404. `get_parameter_available_times`
feeds each product's own `extent.temporal` in `parameter_names`. Area grids
sample at the finest selected product's nadir pixel size through a
`ProjectionGrid` (never a per-cell geostationary forward). Update `crates/api-edr/README.md` with any change here.
Budgets, checked before any work: at most `MAX_QUERY_FETCHES` (8) evicted
scans to download and `MAX_QUERY_PIXELS` of blocks to decode per query
(1024 GOES-R strips, 127 GMGSI chunks, 70 GK2A chunks), summed per product
on its own grid (products may mix 0.5/1/2 km).

## Not yet

MTG is phase 5. GK2A bands other than IR105 wait for a sourced central
wavenumber. A regional (non-global) Mercator grid is refused: only GMGSI needs one, and it is global. A new provider
gets recipes only with its own instrument table in
`ds_core::satellite_recipes`: GK2A AMI and MTG FCI number their bands
differently. WMS, Maps and Tiles serve the composites from
`composites()`: see "RGB composite layers" in `crates/api-wms/CLAUDE.md`.
