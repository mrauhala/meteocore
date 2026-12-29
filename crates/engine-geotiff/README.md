# engine-geotiff

Serves a time series of Cloud-Optimized GeoTIFFs (COGs), one file per
timestep, through OGC API - EDR, WMS, OGC API - Maps and OGC API - Tiles.

## What it solves

Radar composites and similar gridded products are often published as one
GeoTIFF per timestep, in a local directory, an object-store bucket or
behind a STAC API. This engine turns such a series into one collection with
a time axis, without importing or converting the files. It reads only the
tiles a request touches, so a remote COG is not downloaded whole.

## How it works

- **Discovery.** A poll loop runs every `poll_interval_secs` on the server's
  background runtime. It lists the source and reads each file's timestamp
  from its name (`filename_template`, or `filename_pattern` +
  `timestamp_format`). Excluded and hidden names are dropped first, and one
  file is kept per timestamp. A new local file joins once its size holds
  steady over two more polls. A STAC source takes each item's `datetime`:
  the first poll runs at startup without holding it up and lists the last
  hour, later polls list newer items, and a request lists older windows on
  demand. A poll that finds no file keeps the files it had. If a LIST or a
  header read failed, each such poll doubles the wait for the next, up to
  16 intervals; if the listing simply found nothing, the next poll comes at
  the interval, so files a source publishes late are found at once.
- **Metadata.** Each new file's header is read once: tiling, overviews,
  georeferencing, nodata (`GDAL_NODATA`) and scale/offset (GDAL metadata).
  A remote object is read again when the listing names another version of
  it: another size, ETag or, without an ETag, `Last-Modified`.
  A remote file is read by a 512 KiB range request; when those bytes are
  not a COG this reader handles, or the origin ignores `Range`, the file is
  downloaded whole. A header read that fails is never followed by a full
  download: a scanned file waits for the next poll; a STAC item's request
  is a 503, as a failed tile read is, and the next request loads it again.
  A poll reads its new files four at a time, newest first, for at most two
  minutes, and leaves the files it did not reach to the next poll, so a
  backlog never holds back the latest frame.
- **Reading.** A request reads only the tiles that cover its window; a map
  reads the overview level that fits its output resolution. Remote tiles
  are fetched in parallel by byte range; local files are read by position
  through a handle the scan opens, never memory-mapped.
- **Rendering.** Output pixels map to source pixels through a coarse
  projection grid, sampled nearest-neighbour. Pixels outside the source
  footprint are nodata.
- **Time.** A map renders the newest timestep not after the requested
  time, the first one for a time before the series, and the newest one
  without a time. `resolve_time` shares this rule, so caches key on it.
- **Caching.** Each collection caches compressed tiles of remote sources
  (`tile_cache_mb`; a local collection builds no such cache); one
  process-wide cache keeps decoded tiles. A poll that finds new remote
  frames reads the tiles of the newest four into the tile cache, coarsest
  level first and up to `MC_COG_PREWARM_MB` each, so their first views
  mostly skip the storage round trip. A collection no request has read for
  two poll intervals, and at least 30 minutes, warms only its newest frame
  and keeps only that frame's tiles; the poll after a read warms every new
  frame again. Start-up counts as a read.
- **Republished frames.** A timestep can get a new file: a new object
  under another key that wins the timestamp, a remote object overwritten
  in place, or a local file replaced by rename. Cached tiles are keyed on
  the file's identity, so the new file never serves the old one's tiles,
  and a remote one is pre-warmed like a new frame. The poll also moves the
  collection's `content_version`, so the rendered and meta-tile caches
  stop serving the renders made before, and explicit-time responses are
  no longer `immutable`. A STAC listing adds items only at timestamps the
  catalog does not hold, so an item republished under a held timestamp
  joins once the old one has left, for example when its asset was found
  gone. An item with another asset href or `file:size` is then a new
  object: it loads its own header, never the old item's, and is treated
  as above.
- **Remote failures.** A failed tile fetch is retried twice, then the
  request fails with 503, never a nodata gap. An object gone after the
  scan (404, 416, or shorter than the range) draws nodata for that request
  and leaves the catalog. So does a STAC item whose asset is gone before
  its header is read, after that one read; a listing that still names the
  same href and `file:size` does not bring it back. A 401 or 403 is a 503,
  on a tile read or a STAC item's header read, and the timestep stays.

## What it serves

| API | What |
|---|---|
| EDR `position` | the value of the pixel holding the point at every timestep in the `datetime` window (all timesteps without one) |
| EDR `area` | a CoverageJSON Grid over the polygon's bounding box at native resolution; cells outside the polygon are null. A geographic source answers its own pixels; a projected one a regular CRS84 grid, each cell the value of the pixel holding its centre |
| EDR `radius` | the circle as a polygon, answered as `area` |
| WMS | one layer per collection with a `TIME` dimension; GetFeatureInfo reads the EDR position query |
| Maps, Tiles | map images and map tiles of the same raster, with `datetime` |

- One parameter per collection (`parameter`, `unit`). No `locations`,
  `cube`, `trajectory` or `corridor` query, no vertical axis and no model
  runs. An EDR `z` is ignored.
- The native CRS is reported as `EPSG:3067`, `EPSG:3035` or `CRS:84` when
  the grid matches one of those, its parameters on WGS84 or GRS80 (#1192);
  other projections, and those parameters on a sphere or another
  ellipsoid, get no EPSG code.
- The spatial extent reaches a pole the grid holds, at every longitude,
  and is `west > east` across the antimeridian; the map footprint guard
  takes the same extent (#1194).
- Longitudes are read in the raster's own frame, in maps and EDR alike: a
  raster stored from 0° to 360°, or past 180°, draws and answers its
  western hemisphere; a map or area across its seam reads its last columns
  and its first; a Lambert grid near ±180° answers from its own side; and a
  map a turn past ±180° draws the world copy (#1442, #1540).
- The native grid (#1237) is the first loaded file's: its cells in its own
  CRS, with the EPSG code its `ProjectedCSTypeGeoKey` states. When that code
  is the advertised `storageCrs`, the collection description adds
  `storageCrsBbox` and a grid in that CRS. Any projected grid also gets the
  `meteocore:nativeGrid` member, whose CRS is the stated code's URI or else
  the WKT2. See the [api-common README](../api-common/README.md#native-grid).
- Per-query details are in the EDR status page's
  [matrix](../api-edr/README.md#per-engine-query-type-matrix).

## Input files

A file that is not tiled, not georeferenced or not in a supported CRS is
skipped with a warning in the log.

- **Tiled TIFF only.** A strip-based file fails with "Not a tiled TIFF".
  Convert with `gdal_translate -of COG -co COMPRESS=DEFLATE in.tif
  out.tif`; overviews keep zoomed-out maps cheap.
- **Georeferencing:** ModelTiepoint + ModelPixelScale, or an axis-aligned
  ModelTransformation. Rotated or skewed rasters are rejected. The
  tiepoint or matrix gives the corner of a pixel, or its centre when the
  file's `GTRasterTypeGeoKey` is RasterPixelIsPoint (`AREA_OR_POINT=Point`
  in `gdalinfo`), as in GDAL. Releases up to 0.16.0 ignored that key and
  drew and queried a point-registered file half a pixel too far east and
  south.
- **CRS:** geographic (read as WGS84 lon/lat, as is a file without
  GeoKeys), Transverse Mercator, Lambert Conformal Conic 2SP and Lambert
  Azimuthal Equal Area, each on the earth figure the GeoKeys state: the
  semi-major axis with the semi-minor axis or inverse flattening, else an
  EPSG ellipsoid code (#1243). With none stated, WGS84. An unknown
  ellipsoid code, an invalid figure, and a conic on an ellipsoid other
  than WGS84 or GRS 1980 are load errors. So is a GeoKey that names values
  past the end of the double parameters. EPSG:3067 and EPSG:3035 are also
  recognised by code alone.
- **Samples:** UInt8, UInt16, Int16, Float32, Float64; other types fail
  when read. A multi-band file serves one band (`band`), whether the file
  interleaves its bands by pixel or keeps each in a plane of its own (GDAL
  `INTERLEAVE=BAND`), of which only that band's tiles are read. Value = raw ×
  scale + offset; nodata is null. Float32 samples are compared with the
  nodata value rounded to Float32, so a shortened `-3.4028235e+38` matches.
- **No echo:** radar composites often write "measured, nothing found" as a
  raw value of its own, beside nodata. GeoTIFF has no tag for it, so it
  answers as a number, raw × scale + offset (`-32` dBZ, say), until
  `undetect` names the raw value. EDR, and WMS GetFeatureInfo with it, then
  answers null there, as for ODIM files (#1437). Null then means no echo or
  outside the coverage. Maps, and what is derived from them, still draw the
  number.
- **Internal masks are not applied.** A file with a transparency mask is
  read from its image and image overviews, and a masked pixel draws the
  value stored under it. Set nodata where the mask matters.
- **Remote compression:** range reads decode uncompressed, LZW and Deflate
  tiles. Any other compression, sample type or predictor falls back to a
  whole-file download.

## Configuration

In a `collections.d/` file (inside `config.toml` the table is
`[collections.geotiff]`):

```toml
id = "radar"
title = "Radar reflectivity"
description = "5-minute radar reflectivity composite"
engine_type = "geotiff"
apis = ["edr", "wms", "maps", "tiles"]   # any of these four
data_path = "testdata/radar"             # local directory

[geotiff]
filename_template = "radar_%Y%m%dT%H%MZ.tif"
parameter = "reflectivity"
unit = "dBZ"
```

Pick one source. `data_path` is a collection field, outside `[geotiff]`.

| Source | Fields |
|---|---|
| Local directory | `data_path` = a directory; not recursive, symlinks skipped |
| Fixed remote prefix | `data_path = "s3://bucket/prefix/"` (AWS credentials from the environment) or an `http(s)://` URL |
| Date-partitioned bucket | `endpoint` + `bucket` + `prefix_pattern`; unsigned requests, for public buckets |
| STAC API | `stac_url` + `stac_asset_allowlist`; no filename fields needed |

`[geotiff]` fields:

| Field | Default | Meaning |
|---|---|---|
| `filename_template` | – | strftime template; the whole filename must match |
| `filename_pattern`, `timestamp_format` | – | regex with a `timestamp` group, and its chrono format; used as written, so anchor it `^…$` |
| `parameter`, `unit` | required | the collection's one parameter |
| `band` | `1` | 1-based band to read |
| `nodata`, `scale`, `offset` | from the file | override `GDAL_NODATA` and GDAL `SCALE`/`OFFSET` |
| `undetect` | none | raw value, before `scale` and `offset`, meaning "no echo": null in EDR, drawn as its number on maps |
| `poll_interval_secs` | `30` | must be > 0; failing polls back off up to 16×, polls that find nothing do not |
| `exclude_patterns` | `["*.tmp", "*.part"]` | basenames to skip: `*.ext` or an exact name |
| `max_files` | none | keep the newest N timesteps |
| `tile_cache_mb` | `256` | compressed tile cache for remote sources, none for a local one; `0` disables it; `{ min, max }` leaves it to the memory plan within those bounds |
| `endpoint`, `bucket` | – | S3-compatible endpoint and bucket, both or neither |
| `prefix_pattern` | `""` | object prefix with date or hour specifiers; an hour specifier needs a `time_window` of at most 24 h |
| `time_window` | none | ISO 8601 duration, bucket mode only: `-PT2H` past, `PT6H` future |
| `scan_days` | `2` | days of date prefixes to list when there is no `time_window` |
| `stac_url` | – | STAC items endpoint |
| `stac_asset_key` | `"data"` | asset to read from each item |
| `stac_asset_allowlist` | required with `stac_url` | URL prefixes every asset URL must match, each path ending in `/` |

Process-wide settings: `[memory.caches]` keys in `config.toml` (#1313; their `MC_…_MB` variables are deprecated) and environment variables:

| Setting | Default | Meaning |
|---|---|---|
| `[memory.caches] geotiff_decode` (deprecated: `MC_GEOTIFF_DECODE_MEMORY_MB`) | `1024` | memory for transient tile decoding across all GeoTIFF collections; past it a request is a 503 |
| `[memory.caches] geotiff_decoded_chunk` (deprecated: `MC_GEOTIFF_DECODED_CHUNK_CACHE_MB`) | `512` | decoded-tile cache; `0` disables it |
| `MC_COG_TILE_CONCURRENCY` | `16` | remote tile fetches in flight across all requests (1–1024) |
| `MC_COG_PREWARM_MB` | `32` | per-frame cap on the poll-time pre-warm, also at most 1/8 of `tile_cache_mb`; an unread collection warms its newest frame only; `0` turns it off |
| `MC_COG_RANGE_BATCH_TILES` | `1` (off) | coalesce up to N nearby tile reads into one range request (max 16) |

Runnable examples: `radar-no-composite-dbzh-local-cog-wgs84.toml` and
`radar-no-composite-dbzh-local-cog-lcc.toml` read committed sample files;
`radar-eu-composite-dbzh-s3-cog.toml` (bucket) and
`radar-no-composite-dbzh-stac-cog.toml` (STAC) read public upstream data.
All are in [`collections.d/`](../../collections.d/).

## Limits

- Nearest-neighbour sampling only; a geographic source is not wrapped
  across ±180° and is taken as WGS84 without a datum check.
- Other projections, including Stereographic, are not read.
- A file over 100 000 pixels per side, or with a decoded tile over 64 MiB,
  is rejected. Remote objects over 50 MiB are skipped.
- A full-resolution map read over 64 M source pixels is refused (400 in
  Maps and Tiles, an error tile in WMS); overviews avoid it. A COG that
  loses its overviews is refused in every zoomed-out view, which the
  `WmsRefusedTiles` alert reports once it is most of the collection's
  GetMaps for an hour.
- EDR area: at most 1 M values across all timesteps, and at most 20 M
  cell × polygon-vertex tests for a non-rectangular polygon; more is a 400.
  On a projected source the regular grid covers the part of the bbox the
  raster covers. Its step is a pixel's ground size in degrees, its
  longitude step at the grid's latitude nearest the equator, so no cell
  is wider than a pixel and poleward cells are finer: a 4° × 1.3° box at
  68°N on a 250 m TM35FIN grid is 684 × 581 cells. The answer can hold
  more cells than the raster has pixels, and both budgets count its
  cells. The pixel window read for it is held to 1 M pixels per timestep
  as well.
- STAC: an asset the reader cannot read by range is downloaded whole, and
  at most 50 MiB of it is read whatever its `file:size` or HEAD states; a
  collection document or `/items` page is read up to 16 MiB.
- STAC: an EDR query whose window holds more than 400 items without loaded
  metadata is a 400, and so is one whose on-demand listing does not finish
  within 1000 pages or 10 minutes. Until an item's header loads, the native
  CRS is reported as `CRS:84`. After three failed on-demand STAC listings in
  a row, the collection's map and EDR requests fail at once for 5 minutes.
- Local files: replace them by atomic rename, never by writing in place.
  Each catalogued file stays open, one descriptor each, and is read by
  position: a read past the end of a file shortened in place answers 503,
  and a file rewritten in place may give torn pixels, until the next poll
  reads it again. The server raises its soft open-file limit to the hard
  limit at boot and warns when that is below 8192; bound a large directory
  with `max_files` or `time_window`.
- `--auto-collections` skips GeoTIFF directories; configure them explicitly.

## Testing

```bash
cargo test -p engine-geotiff
```

Fixtures: `testdata/radar/` (WGS84 radar COGs), `testdata/radar-tm35fin/`
(an EPSG:3067 COG), `tests/fixtures/lcc_sphere.tif` (a spherical LCC
grid), `tests/fixtures/laea-polar/` (a polar LAEA grid around the North
Pole on the EASE-Grid sphere), `tests/fixtures/tm_airy.tif` (a TM grid on
Airy 1830 by its axes), `tests/fixtures/laea_bessel_code.tif` (a LAEA
grid on Bessel 1841 by its EPSG ellipsoid code alone) and
`tests/fixtures/mask-cog/` (a COG with an internal mask and overviews).
`tests/fixtures/bands/` holds small files in the layouts GDAL writes,
bands by pixel or by plane, the horizontal predictor and either byte order,
with their generator, `generate.sh`.
`tests/fixtures/pixel_is_point.tif` and `pixel_is_point_matrix.tif` hold one
point-registered grid by its tiepoint and by its matrix.
Remote and STAC paths run against in-memory object stores and
in-process HTTP servers. The ignored tests (`-- --ignored`) call the public
MET Norway STAC API or measure a COG named by an environment variable.
Benchmarks run with `cargo bench -p engine-geotiff`; the
`fuzz_tiff_metadata` target in `fuzz/` exercises the header parser.

Contributor rules and gotchas are in [CLAUDE.md](CLAUDE.md).
