# engine-zarr

Serves gridded data from Zarr V2/V3 stores with CF metadata through OGC API -
EDR, WMS 1.3.0, OGC API - Maps and OGC API - Tiles (`engine_type = "zarr"`).
It can also read Icechunk repositories.

## What it solves

Reanalyses and model forecasts are often published as Zarr stores in object
storage: one array per variable, split into compressed chunks that can be
fetched one at a time. This engine serves such a store in place, from a local
directory, S3 or HTTP. A request reads only the chunks under its point, area
or map window. Nothing is converted or copied first.

## How it works

- **Format.** The `zarrs` crate parses metadata and decodes chunks (gzip,
  Blosc, CRC32C, sharding, transpose); zstd is engine-zarr's own codec. CF
  rules are applied here.
- **zstd.** engine-zarr registers its own `zstd` codec for Zarr V3 and V2,
  and zarrs' `zstd` feature is off. Its decoder ignores the chunk's
  size, and it would link a second zstd line, 0.13. The plugin reads
  and writes the same metadata as zarrs' codec, `level` and `checksum`, and
  for V2 also numcodecs' level-only form. It decodes through the same
  bounded path as gzip and Blosc, below. Legacy zstd frames, the pre-v0.8
  formats from before 2016, are not decoded in plain builds; an Icechunk
  build decodes them, since Icechunk enables zstd's `legacy` feature.
- **Catalog.** The engine lists the root group's arrays one level deep. A
  1-D array named after its own dimension is a coordinate variable; every
  other array on the latitude/longitude grid is a parameter, in name order.
  Dimension names come from V3 `dimension_names` or the V2
  `_ARRAY_DIMENSIONS` attribute. Axes are recognised by the coordinate's CF
  `standard_name`, then its `units`, then its name.
- **Poll and swap.** Every `poll_interval_secs`, on the server's background
  poll runtime, the catalog is rebuilt and swapped in atomically with the
  map metadata. A failed rebuild keeps the previous catalog.
- **Values.** A value is `raw * scale_factor + add_offset`. Raw values equal
  to `_FillValue`, `missing_value` or the array's Zarr fill value, and NaN
  or infinite values, are null.
- **Units.** Values are served in the display unit of the array's CF
  `units`, in any spelling: K → °C, Pa → hPa, kg m⁻² → mm, kg m⁻² s⁻¹ →
  mm/h, proportion → %, and CF's `1` → % when the array's
  `standard_name` is `relative_humidity` or ends in `_area_fraction` (or
  `_area_fraction_in_atmosphere_layer`). Other units are served as the store
  spells them. Every API, derived wind included, reads the converted
  values and reports the converted unit.
- **Reads.** A position reads the 2×2 cells around the point over the
  requested time span. An area, a trajectory segment or a map reads one
  window over its bounding box plus one cell. Sampling is bilinear; when a
  corner is null it takes the nearest corner, else any corner with data.
- **Plain stores** go through `ds-storage`. Each object is fetched whole and
  kept in a byte cache (`cache_mb`); byte ranges are sliced from it.
  Concurrent requests for one object share one download.
- **Icechunk repositories** (Cargo feature `icechunk`) use Icechunk's own
  storage, pinned to one snapshot per catalog. Reads fetch byte ranges,
  kept compressed in a payload cache (`cache_mb`); decoded inner chunks are
  cached too (`decoded_cache_mb`), and up to four chunks decode in
  parallel. The payload cache is engine-zarr's, in a wrapper around the
  repository's storage that also counts its requests and bytes.
- **Loading ahead.** An Icechunk catalog build loads each variable's
  manifest and the default run's shard indexes (a store without runs: its
  latest step's), eight at a time, before the snapshot is published. The
  shard indexes stay with the catalog, up to 512 KiB per variable, so a
  cold inner chunk is one request. The loading stops after 30 s: the
  catalog then publishes with what has loaded, and reads fetch the rest.
  The previous catalog serves until then.
- **Fetching together.** An Icechunk position, `MULTIPOINT`, area or
  trajectory query first fetches the cold inner chunks of all its
  variables, points and windows, eight at a time. Its reads then decode
  them one variable after another, as before. Each fetched range waits in
  a staging area outside the payload cache until its decode asks for it.
  The decode's read then misses the payload cache and fills it, as a read
  from storage would, so the cache's hits, admissions and evictions are
  those of serial reads. Only chunks a decode reads as one range are
  fetched this way: their outermost codec is Blosc, gzip or zstd, their
  shard index is resident, and the decoded cache neither has them nor is
  filling them for another read. The staging area holds at most what one
  shard of the payload cache holds, shared by concurrent queries: each
  range reserves its room first, and one that does not fit is refused,
  never made room for by dropping another query's. A range no decode takes
  is dropped after 30 s, at the next staging call or scrape. While it is
  fetched, a range takes memory from the read budget only while half the
  budget stays free for requests, without waiting. A range refused either
  room, a fetch that fails, a query with one cold chunk and a plain store
  all read as before. A position or `MULTIPOINT` response past the API's
  million-value cap is refused before anything is read. Shards of runs other than the default are fetched ahead only
  once a first read has loaded their index. A range that waits for its
  decode keeps one copy of its bytes reserved.
- **Memory admission.** A read first reserves its estimated source buffers
  from one process-wide budget, `[memory.caches] zarr_read` (default 1024 MiB,
  an estimate, not a RAM limit); one that does not fit fails at once with
  503. Each chunk it decodes takes four times its decoded size, twice its
  stored size, for Blosc up to three times the encoder's block, and 256 KiB
  for the decoders' own state. An Icechunk read decodes up to four chunks at
  once, but a second one only while half the budget stays free, so one
  request's fan-out does not refuse another's first chunk. gzip, zstd and Blosc output is capped at the chunk's decoded size,
  and a Blosc block must be a whole number of elements. Coordinate
  variables, read at each catalog build, take nothing from the budget:
  each is at most 4 Mi values by its metadata, decodes through the same
  capped codecs, and has stored chunks of at most 36 MiB, by the size the
  store states before the read. An Icechunk chunk range over 4 GiB is
  refused, and a metadata object over 256 MiB, or one whose zstd frame
  may decode to over 1 GiB.
- **Diagnostics.** Catalog builds log chunk shapes and warn when each time
  step is one whole-field chunk (a point time series then decodes whole
  fields). `/metrics` has `zarr_read_*` and `zarr_decoded_cache_*`; for
  Icechunk also `zarr_icechunk_payload_cache_*`,
  `zarr_icechunk_storage_{requests,read_bytes}_total`,
  `zarr_icechunk_prefetched_ranges_total` (each planned range once, by
  outcome: used, unused, skipped, serial, failed, expired),
  `zarr_icechunk_staged_bytes` (ranges fetched ahead and not yet taken) and `zarr_icechunk_preloads_stopped_total`, per
  collection.
  `/admin/cache-plan` lists the payload cache.

## What it serves

| Trait | APIs | Notes |
|---|---|---|
| `EdrEngine` | EDR | `position`, `area`, `radius`, `trajectory`; model runs as instances |
| `MapEngine` | WMS, Maps, Tiles | One layer per variable; the first is the default |
| `WindSource` | all of the above | Wind derived from u/v components (below) |

**EDR.**

- Without `parameter-name` a query covers every variable; names ignore
  case and an unknown one is a 400. Without `datetime` it covers every step
  of the run, else the steps in the interval, ends included (none: 404).
- `position` takes `POINT(lon lat)`; a `MULTIPOINT` is answered point by
  point, after one fetch of every point's cold chunks. A point off the
  grid is null.
- `area` returns a CRS84 grid over the polygon's bounding box at the
  store's resolution while the answer fits the 1 M-value budget, evenly coarser past it (the domain's `meteocore:resolution` member then gives the native and served cell size). Cells outside the polygon
  are null; a polygon outside the extent is a 404. A box crossing the
  antimeridian is read as two windows. `radius` is answered as an area.
- `trajectory` takes a WKT `LINESTRING` (also `Z`, `M`, `ZM`), densified at
  the grid spacing and read in path segments. A Z coordinate is ignored.
- No `locations` or `cube` queries. See the
  [Per-engine query-type matrix](../api-edr/README.md#per-engine-query-type-matrix).

**Maps.** A requested instant (WMS `TIME`, Maps/Tiles `datetime`) draws
the nearest step; without one, the last step. The run is the latest unless
WMS `DIM_REFERENCE_TIME` or a Maps/Tiles `subset=reference_time(…)` names
another, the latest included: that run is drawn exactly, its own last step
without a time, and an instant outside it is the API's exception or no
data. A bounding box off the grid renders
transparent. Projected output CRSs are sampled through a coarse projection
grid, never per pixel.

**Model runs.** With a reference-time axis and a lead axis (CF
`forecast_reference_time` and `forecast_period`, or names such as
`init_time` and `lead_time`), each run is an EDR instance and a WMS
`DIM_REFERENCE_TIME` value. The latest run is the default; its valid times
(run + lead) are the time axis.

**When a run is published.** A run is served once its reference time is in
the version a poll read: the Icechunk branch tip, tag or snapshot, or a
plain store as it stands. It gets every lead on the lead axis; the engine
does not check which steps hold data.

- dynamical.org's materialized Icechunk forecasts move `main` straight to
  each finished update commit, so a half-written run is never served.
- A store that writes a run in pieces, committing each to its tip or
  updating a plain store in place, serves the steps not yet written as
  nulls until a later write fills them. dynamical.org's `*_virtual` stores
  commit this way; this engine cannot read them, since their chunks are
  virtual (see Limits).
- dynamical.org's `ingested_forecast_length` coordinate is not read: their
  materialized stores leave it NaN for every run.

**Derived wind.** Components are paired by CF `standard_name`
(`eastward_wind`/`northward_wind` or `x_wind`/`y_wind`); `wind_u_10m` gives
`wind_speed_10m` and `wind_direction_10m`. Speed is served on every API,
direction in EDR only. `derive_wind = false` on the collection opts out.

**Derived geopotential height.** An array whose `standard_name` is
`geopotential` (in m² s⁻², served as stored) gives its height ÷ g₀ in gpm on
every API, unless the store has a `geopotential_height` at that level:
`geopotential` → `geopotential_height`, ERA5's `z` → `gh`.
`derive_geopotential_height = false` on the collection opts out.

**Derived relative humidity and dew point.** An `air_temperature` with a
`dew_point_temperature` gives the relative humidity over liquid water, in
%, and one with a `relative_humidity` the dew point, in the temperature's
served unit, on every API, unless the store has that quantity already:
ERA5's `t2m`/`d2m` → `r2`, `air_temperature_2m` with
`relative_humidity_2m` → `dew_point_temperature_2m`. The store has no
vertical axis, so every array counts as one level, and specific humidity
gives nothing (it needs a pressure). `derive_humidity = false` on the
collection opts out.

## Configuration

```toml
id = "zarr-era5-t2m-local"
engine_type = "zarr"
apis = ["edr", "wms", "maps", "tiles"]   # default ["edr"]

[zarr]
data_path = "testdata/zarr-era5-t2m"

[wms]
colormap = "pressure"   # the collection layer draws msl, the first variable
```

In `config.toml` the tables are `[collections.zarr]` and `[collections.wms]`.
Set colormap ranges in the served units (°C, not K). Without a `[wms]`
palette, each variable's layer, and the collection layer drawing the first
variable, take the built-in default style the variable's name and unit
select. On a store with several variables, that default also comes before
the `[wms]` palette on each variable's own layer. A layer that neither
styles draws a generic palette.

| Field | Default | Meaning |
|---|---|---|
| `data_path` | – | Local store root, or an `s3://` or `http(s)://` URL |
| `endpoint`, `bucket` | – | S3 source instead of `data_path`; needs `path` too |
| `path` | – | Store path in the bucket, or a sub-path under `data_path`; relative on every platform: no leading `/` or `\`, no drive, no `..` |
| `parameters` | every variable | Variables to serve (names ignore case) |
| `poll_interval_secs` | `300` | Catalog rebuild period; must be above 0 |
| `cache_mb` | `256` | Plain: whole-object byte cache. Icechunk: compressed chunk-range cache (`zarr_icechunk_payload_cache`). `0` keeps nothing; `{ min, max }` leaves it to the memory plan within those bounds |
| `zarr_version` | – | `2` or `3`; validated only, the version is read from the metadata |

**Icechunk.** A `[zarr.icechunk]` table reads the source (a local
`data_path` directory, or `endpoint` + `bucket` + `path`) as an Icechunk
repository. The server must be built with `--features icechunk`, or the
collection fails to load. Each poll resolves the selected version and
rebuilds the catalog only when the snapshot changes; requests in flight keep
theirs. At most one of `branch`, `tag` and `snapshot` may be set.

| Field | Default | Meaning |
|---|---|---|
| `branch` | `main` | Read the head of this branch |
| `tag` | – | Read this tag |
| `snapshot` | – | Read this snapshot id |
| `decoded_cache_mb` | `256` | Decoded inner-chunk cache, on top of `cache_mb`; `0` keeps nothing; `{ min, max }` leaves it to the memory plan within those bounds |
| `region` | – | S3 region of the repository |
| `force_path_style` | `true` | S3 path-style addressing; `false` for virtual-host style |

**Examples** in [`collections.d/`](../../collections.d/): `zarr-era5-t2m-local`
serves the committed fixture. The disabled `ecmwf-aifs-single-icechunk`,
`noaa-gfs-icechunk` and `dwd-icon-eu` read public dynamical.org Icechunk
forecasts on AWS; drop `.disabled` and build with `icechunk` to run one.

## Limits

- A store needs a time axis and 1-D, monotonic latitude and longitude axes;
  a projected grid or 2-D latitude/longitude fails to load. Non-standard CF
  calendars are read as proleptic Gregorian.
- One grid per collection. Variables off the first variable's grid, or of a
  type other than signed or unsigned 8–64-bit integers, `float32` and
  `float64`, are skipped with a WARN. Any other dimension (a level, an
  ensemble member) is read at index 0; there is no vertical axis.
- Longitudes are not normalised: on a 0…360° store, negative longitudes
  fall off the grid, and maps do not wrap past the store's longitude range.
  In an area across the antimeridian, cells within half a cell of ±180° are
  sampled from one side only, or are null.
- An area reads at most 8 variables and a trajectory at most 64 segment ×
  variable windows; more is a 400. An area's native read (cells × steps ×
  variables) must also stay within 1 M values.
- Plain stores fetch whole objects, so a sharded store downloads whole
  shards. They are not snapshot-isolated: a read that misses the cache after
  a poll replaced its catalog fails with 503, and every successful poll
  invalidates rendered map caches, even when the data did not change.
- `endpoint` + `bucket` and Icechunk read anonymously (public data only);
  an `s3://` `data_path` takes credentials from the AWS environment.
  Icechunk takes no URL `data_path` and cannot read virtual chunks (chunks
  stored outside the repository).

## Testing

```sh
cargo test -p engine-zarr                       # plain Zarr
cargo test -p engine-zarr --features icechunk   # adds the Icechunk tests
cargo run -p engine-zarr --example gen_fixture  # regenerate the fixture
```

`testdata/zarr-era5-t2m` is a committed Zarr V3 store: 4 steps on a 12 × 16
grid with `msl` (Pa), `mtpr` (kg m⁻² s⁻¹), `t2m` (K, `float32`) and
`t2m_packed` (K, `int16`, packed, a 2 × 2 block of fill cells in the first
step), served in hPa, mm/h and °C. Every field is linear in latitude and
longitude, so bilinear results are exact. `tests/integration.rs` queries it
and writes forecast, antimeridian and zstd stores to temporary directories.
`tests/icechunk.rs` writes a local repository; its `#[ignore]`d probes read
the live public ones. Unit tests in `src/` cover codec caps, memory
admission, caches, refresh and unit conversion.

Contributor rules for this crate are in [CLAUDE.md](CLAUDE.md).
