# engine-grib

Serves GRIB2 numerical weather prediction (NWP) forecasts through OGC API -
EDR, OGC API - Maps, OGC API - Tiles and WMS 1.3.0.

## What it solves

NWP centres publish each model run as one large GRIB2 file per forecast
step, each holding hundreds of fields, often with a small index sidecar
that gives every message's byte offset. One field at one step should not
cost a whole-file download. This engine builds its catalogue of runs, steps
and fields from the sidecars alone and fetches single messages with
byte-range reads when a request needs them. One collection (or one per
level type) exposes every parameter; each retained run is an EDR instance.

## How it works

- **Discovery.** A poll loop on the server's background runtime lists the
  sidecars: for a remote source, the runs of today and yesterday (UTC)
  from `prefix_pattern`, newest first, until `max_runs` runs have files,
  or one more while the newest run publishes and after a start that
  cannot tell whether it does (see `max_runs` below). The older runs a poll has listed count without being
  listed again, so a poll with nothing new lists only the newest run and
  the newer prefixes still empty; for `data_path`, one fixed prefix.
  Older runs are re-listed hourly to catch late steps. The sidecars of a
  run `max_runs` evicted are not read again while listed unchanged, nor
  is one holding none of the `parameters`, nor one whose step is outside
  `time_window`, until the step enters it.
  Temporary names and hidden folders are skipped. New
  sidecars are fetched eight at a time; the data file is the index path
  with `index_suffix` replaced by `data_suffix`, and files of one run and
  step are merged.
- **Files found by name.** Some producers publish one message per file and
  no sidecars, on a server that cannot be listed: `[grib.files]` below.
  The poll asks for the files of the newest runs by name (HEAD), and a run
  is served once every file listed in the configuration is there.
- **Restarts.** With `[server] state_dir`, the catalog's index files are
  kept in `<state_dir>/<collection id>.grib.state`: gzip-compressed JSON
  of each file's listed size and last-modified time, run, step and
  messages, about 1.2 MB for three runs of 290 ECMWF IFS index files. The
  poll writes it at most every five minutes when the catalog changed, at
  least hourly when it did not, and a graceful shutdown writes it once
  more, so a redeploy keeps every index file read before it. After a
  restart the first scan lists as
  before and reads only the index files it lists new or with another size
  or last-modified time: no GET for a file the snapshot holds, so a store
  refusing GETs while a run publishes no longer leaves the collection
  without runs. The snapshot also holds the files with none of the
  `parameters`; those of steps outside `time_window` are read once more.
  It also says when the newest run has finished publishing: a restart then
  does not read the run below the kept ones. A file the store no longer lists is dropped. A missing,
  corrupt or older-format snapshot, or one written under another store,
  index format or `parameters` list, is logged at INFO and the scan reads
  every index file, as without `state_dir`. The boot log gives the
  snapshot's size and age and how long it took to decode.
- **Metadata.** Each scan reads the headers of up to 32 messages, eight at
  a time, without unpacking values: the WMO triple, grid geometry and u/v
  frame give labels, units and the spatial extent.
- **Reads.** A query fetches one message by byte range and decodes it to an
  `f32` grid, kept in an LRU cache (`grid_cache_mb`). An optional cache of
  compressed messages (`message_cache_mb`) saves the download on a
  decoded-grid miss. Both caches are per source, shared by its level views.
  A full cache keeps a new entry until its next read in a ring sized for
  one decoded 0.1° field, which takes a `grid_cache_mb` of 52 or more:
  below, a 0.1° map decodes each frame several times. `/admin/cache-plan`
  reports each cache's demand, 16 decoded fields of the source's grid and
  16 of its mean messages, and suggests sizes.
- **Long EDR windows.** An EDR query (position, trajectory, area, radius,
  cube) whose fields, at the grid's decoded size, add up to more than
  `grid_cache_mb` reads them without keeping them: inserting them would
  evict its own fields before any reuse, and every grid the maps keep
  there. It still uses a grid already in the cache, waits for one another
  request is decoding, and fills the message cache. Each field it reads
  around the cache counts in `grid_cache_bypass_total`, not as a miss, so
  a meteogram's one-pass read stays out of the maps' hit ratio. A window
  that fits is cached as before, so a repeat is all hits. To make repeats
  of long windows cheap, set `message_cache_mb`: a compressed GFS 0.25°
  message is about 0.6 MB against 4 MB decoded, an IFS 0.1° one about
  1.3 MB against 26 MB. A position query whose messages fit it keeps them
  for its next run, even once the cache is full.
- **Point reads of CCSDS fields.** A position query on a template 5.42
  field (ECMWF IFS and AIFS) decodes only the blocks of 4096 values that
  hold its points' neighbours, bit for bit the full decode's values. The
  first read of a message the message cache keeps decodes it, building no
  grid, only through the last block its points need (11 % of the decode
  at 60°N, 0.25°), and indexes where each of those blocks starts; a later
  point further on extends the index from the cached message, with no GET.
  A complete index is about 1.2 KB at 0.25°, 6.5 KB at 0.1°
  (`point_index_cache_mb`); the pre-warm, and a message read for one field
  alone, index all of it. A grid already in the cache is used as it is;
  nothing is inserted. Other packings, bitmaps, and fields the grid cache
  would keep while no message cache is set are decoded in full. Without a
  message cache, or one too small for the query's messages, the query also
  fetches only bytes: one range GET of an indexed message's needed blocks,
  else a prefix predicted from an indexed message of the same parameter,
  plus at most one continuation. About 15 % of a message at 60°N, 80 % at
  34°S, a few kilobytes once indexed.
- **Point reads of GFS fields.** Template 5.3 (complex packing with
  spatial differencing, all of GFS 0.25°) reads alike, by grid rows: every
  value is a running sum of the differences before it, so the index keeps
  the decoder's state at each row's first value and the message's group
  descriptors: about 110 KB per message at 0.25°, against 1–6 KB for a
  CCSDS index. A point then decodes two rows, bit for bit the full decode's
  values. From a cached message the first read decodes only through the
  row after its point's (18 % of the values at 60°N), and later points
  extend the index, as for CCSDS.
  Partial fetches: a prefix through the point's last value, about 24 % of
  a message at 60°N, 39 % at 35°N and 78 % at 34°S, then one range GET of
  the point's rows, 1.3–2.3 KB.
  A field with a bitmap (soil and other land fields) places its values
  through the bitmap, which precedes the data: it always reads a prefix,
  about 55 % of SOILW at 60°N.
- **Sampling.** Points, paths and map pixels are interpolated bilinearly in
  `f64`, then converted to display units; map tiles store `f32`. CRS:84 and
  Web Mercator output map each column's longitude and each row's latitude
  once, and sample every pixel exactly where they cross. Projected
  output CRSs map pixels through a coarse projection grid. An EDR query
  reads each field once, sampling every point from it, up to 16 fields at a
  time: as many as keep 256 MiB of decoded values in flight, at least four.
  A 0.25° global grid (4 MB a field) reads 16 at a time, a 0.1° one (26 MB)
  ten. Before the grid's geometry is known, four.
- **Units.** The source unit comes from a built-in subset of WMO Code
  Table 4.2 plus ECMWF local numbers (cloud cover, land-sea mask,
  precipitation and snow in metres of water). Display conversions: K → °C
  (temperature differences stay K), Pa → hPa, kg m⁻² → mm, kg m⁻² s⁻¹ →
  mm/h (× 3600, precipitation rates such as `PRATE` and ECMWF `tprate`),
  metres of water → mm, proportion → %; other units pass unchanged.
  Geopotential (`z`, `GP`) stays in m² s⁻²: its height is another
  quantity. An unknown triple is labelled by its short name, unitless.
  A rate accumulated over a time interval (template 4.8 or 4.11, Code
  Table 4.10 type 1) is the amount, as eccodes reads it: AIFS `tp`, `cp`
  and `sf` (0/1/52, 0/1/37, 0/1/53) are Total precipitation, Convective
  precipitation and Snowfall water equivalent in kg m⁻² → mm, while
  IFS `tprate`, the same 0/1/52 unprocessed, stays a rate in mm/h.

## What it serves

`GribEngine` implements `EdrEngine`, `MapEngine` and
`ds_core::wind::WindSource`. Allowed `apis`: `edr`, `wms`, `maps`, `tiles`.
The [EDR status page](../api-edr/README.md#per-engine-query-type-matrix)
compares engines.

| API | Query | Notes |
|---|---|---|
| EDR | `position` (also `MULTIPOINT`) | `PointSeries`; one `VerticalProfile` per step when several levels are selected. A field that cannot be read samples null; one whose object store kept answering 429, 502, 503 or 504 through all of its retries fails the query with 503 |
| EDR | `area`, `radius` | native grid nodes over the polygon's bounding box; nodes outside the polygon are null |
| EDR | `trajectory` | WKT `LINESTRING`, `Z`, `M`, `ZM`, densified at the grid spacing. Fields that cannot be read sample null and throttled ones fail the query, as for `position` |
| EDR | `cube` | pressure and model-level views only; `[t, z, y, x]`, nearest native node |
| EDR | `/instances` | one per retained run |
| WMS, Maps, Tiles | raster | one layer per parameter (`parameter-name`; WMS `{collection}/{parameter}`); WMS GetFeatureInfo runs the EDR position query |

- **EDR time.** `datetime` matches steps exactly: an instant without a step
  is a 404, an interval takes every step inside it. Without `datetime`, a
  position returns every step of the latest run, an area, radius or cube
  its last step. Runs carrying every named parameter are preferred. A
  pinned `reference_time` never falls back to another run.
- **EDR parameters.** Without `parameter-name`, a pressure or model view
  returns all its parameters, a single-level view the products of the
  selected steps, and a collection without `level_types` only their
  near-surface products.
- **Map time.** `time` snaps to the nearest step of the newest run whose
  valid-time range covers it; a time outside every run is an error (400 in
  Maps and Tiles). No time draws the newest run's last step. A parameter
  present at only some steps (hour-window aggregates, maxima) has its own
  time axis and renders from the run and step that carry it.
- **Levels.** On pressure and model views, EDR `z` selects levels exactly.
  A map's WMS `ELEVATION` or Maps/Tiles `elevation` draws the nearest of
  the parameter's own levels in the selected run (#1477), midway the one
  nearer the ground; a map without one draws its largest level value
  there. The map APIs key their caches on the level drawn.
- **Wind.** The engine reports each u/v message's triple, level and earth-
  or grid-relative flag. The server's shared wrapper derives speed (`10si`,
  `WIND`, …) on every API and direction in EDR, unless the collection sets
  `derive_wind = false`.
- **Geopotential height.** A view with geopotential (0/3/4) in m² s⁻² and
  no geopotential height (0/3/5) at that level gets one derived, z ÷ g₀ in
  gpm, on every API: `z` → `gh`, wgrib2 `GP` → `HGT`. On a single-level
  view `z` is the surface geopotential and `gh` the terrain height. The
  ECMWF pressure levels ship `gh` and get no second one.
  `derive_geopotential_height = false` opts out.
- **Relative humidity and dew point.** Where a view has temperature (0/0/0)
  and a dew point (0/0/6), relative humidity (0/1/1) or, on a pressure
  view, specific humidity (0/1/0) at a level, but not the other quantity,
  it is derived on every API from the served units: `2t`/`2d` → `2r`;
  pressure-level `t`/`q` → `r` and `dpt`, from each level's pressure;
  wgrib2 `TMP` with `DPT`, `RH` or `SPFH` → `RH` or `DPT`. Relative
  humidity is over liquid water. GFS's 2 m `RH` and `DPT` are native and
  get no second one; specific humidity at a single level gives nothing (it
  would need the surface pressure). `derive_humidity = false` opts out.

## Configuration

```toml
[[collections]]
id = "ecmwf-ifs"
title = "ECMWF IFS Global Forecast"
description = "IFS deterministic forecast (0.25 deg) from ECMWF open data"
engine_type = "grib"
apis = ["edr", "wms", "maps", "tiles"]

[collections.grib]
endpoint = "https://s3.eu-central-1.amazonaws.com"
bucket = "ecmwf-forecasts"
prefix_pattern = "%Y%m%d/{run}z/ifs/0p25/oper/"
max_runs = 1
level_types = ["single", "pressure"]
parameters = ["2t", "10u", "10v", "msl", "tp", "t", "z"]
```

| Field | Default | Meaning |
|---|---|---|
| `data_path` | – | Local directory, or `s3://` / `http(s)://` URL, holding data files and sidecars. Excludes `endpoint`/`bucket` and `[grib.azure]`. An `s3://` URL uses AWS credentials from the environment. |
| `endpoint`, `bucket` | – | Remote store, both required. Requests are unsigned, so the bucket must allow anonymous reads. An AWS or CloudFerro endpoint is read as S3, any other as plain HTTP. |
| `[grib.azure]` | – | Azure Blob container read with a SAS token, in place of `endpoint`/`bucket`; see below. |
| `[grib.fallback]` | – | Second remote source of the same files, read while the first throttles or cannot be reached; see below. |
| `prefix_pattern` | – | Required with `endpoint` or `[grib.azure]`: strftime date fields plus `{run}` (each run hour, two digits). `%H` and braces other than `{run}` are rejected. With `data_path`: optional literal sub-prefix. |
| `run_hours` | `[0, 6, 12, 18]` | Hours substituted into `{run}`, each 0–23. |
| `index_format` | `"ecmwf-json"` | `"ecmwf-json"` (JSON lines, `_offset`/`_length`) or `"wgrib2"` (colon-separated text). |
| `index_suffix` | `".index"` | Suffix of index files. |
| `data_suffix` | `".grib2"` | Replaces `index_suffix` to name the data file; `""` for GFS names. |
| `filename_contains` | – | Keep only index paths containing this substring. |
| `parameters` | all | Parameter filter; set it for wgrib2 sources (a GFS 0.25° file holds about 700 messages). A wgrib2 base name (`APCP`) also selects its window keys (`APCP_acc_6h`). A step with none of them, such as the analysis of a precipitation-only collection, is not advertised. |
| `level_types` | – | Non-empty list of `"single"`, `"pressure"`, `"model"`. |
| `poll_interval_secs` | `600` | Poll cadence, > 0. |
| `max_runs` | none | Keep the newest N runs that have finished publishing, and the newest run on top of them while it publishes: until no poll has seen a new or rewritten index file of it for 30 minutes, by the server's clock. A new run's first steps then add to the forecast horizon and instances rather than replacing the oldest run. After a start one more run is listed, read and kept for 30 minutes, since a start cannot tell whether the newest run still publishes, unless the catalog snapshot (`[server] state_dir`) says that run had finished and the store still lists its files unchanged. Unset keeps every run found. |
| `expected_steps` | none | The steps the producer publishes, by run hour, so the newest run is known to have finished; see below. Needs `max_runs`. |
| `time_window` | none | ISO 8601 duration relative to the current time: `-PT12H` keeps steps valid in the last 12 h, `P5D` in the next 5 days. |
| `grid_cache_mb` | `256` | Decoded-grid cache per source; `0` disables it. An EDR query over more fields than it holds reads around it; `{ min, max }` leaves it to the memory plan within those bounds. |
| `message_cache_mb` | `0` | Compressed-message cache per source; `0` disables it; `{ min, max }` leaves it to the memory plan within those bounds. |
| `point_index_cache_mb` | 25 % of `message_cache_mb`, at least `16` | Point-index cache per source, one shard, for CCSDS and template 5.3 fields; `0` decodes every position field in full. An index is 1–6 KB for CCSDS and 100–140 KB for GFS 0.25°, 13–23 % of its message. Unset, it follows the message cache, so the indexes of the messages it keeps stay resident: 256 MiB for `message_cache_mb = 1024`. A value set, `0` included, is the size; `{ min, max }` leaves it to the memory plan within those bounds. |
| `prewarm` | `true` | As the poll catalogues new steps of the newest run, fetch their messages of the parameters and levels EDR position queries read in the last 24 h into the message cache and index them. At most 25 % of `message_cache_mb` per run, earliest steps first, two GETs at a time; nothing without a message cache or a recent read, and nothing of a parameter level whose messages of the run the cache cannot hold. Reads are remembered in memory only. |
| `read_ahead` | `3` | Steps a map animation reads ahead: when a WMS, Maps or Tiles view draws a step within a minute of the step before, fetch the messages it would draw at the run's next `read_ahead` steps carrying the parameter into the message cache, on the GRIB I/O runtime. Queued, in flight and unread within half the cache's cold ring and 25 % of `message_cache_mb`, a fill unread for two minutes no longer counted, two GETs at a time together with the pre-warm, nothing either cache holds. Fills are admitted undecoded and read once without promotion; one that does not decode is evicted when read. A request for a message being read ahead joins that GET for at most half its remaining time. At most `12`; `0` turns it off. |

`expected_steps` tells the engine when a run is complete, which an index
file does not. Producers publish a fixed list of steps per run hour. ECMWF IFS
open data has 85 at 00Z and 12Z, and 49 at 06Z and 18Z:

```toml
[collections.grib.expected_steps]
"00" = "0/144/3,150/360/6"
"06" = "0/144/3"
"12" = "0/144/3,150/360/6"
"18" = "0/144/3"
```

A key is a run hour in two digits. A value is a comma-separated list of hours
and `first/last/every` ranges, both ends included. A malformed value, a range
that does not end on its last step, and a run hour not in `run_hours` when
`prefix_pattern` uses `{run}` are load errors.

- The newest run has finished as soon as a poll has read an index file of
  every listed step, and the run it replaces is evicted then, not 30 minutes
  later. A step counts though `parameters` or `time_window` keeps none of it.
- A run that lacks a listed step finishes by the 30-minute rule, as without
  the setting, with one WARN naming the missing steps. A WARN at every run
  means the producer has changed its schedule.
- A run hour not listed keeps the 30-minute rule.
- List the whole schedule. One that is too short ends the run early: the run
  it replaces is evicted while later steps are still to come. They are served
  as they arrive, with no WARN.
- With several index files per step, such as separate surface and pressure
  files, a step counts from the first one read.

`[grib.azure]` (`[collections.grib.azure]` in `config.toml`) names an Azure
Blob container whose token endpoint issues shared access signature (SAS)
tokens without credentials:

| Field | Default | Meaning |
|---|---|---|
| `account` | required | Storage account. |
| `container` | required | Blob container in it. |
| `token_url` | required | URL that answers a token for the container as `{"token": "…", "msft:expiry": "…"}`. |
| `endpoint` | `https://{account}.blob.core.windows.net` | Blob service URL, for a sovereign cloud or an emulator. |

Both URLs must be https (http only to a loopback address), without
credentials or a query. An unknown key is a load error. The token is fetched
by the first read, renewed before it expires and shared by every collection
on the container. While it cannot be had, or the container refuses it, reads
answer 503 and a WARN names the container. ECMWF's open data is mirrored this
way, with the keys of its AWS bucket:

```toml
[collections.grib]
prefix_pattern = "%Y%m%d/{run}z/ifs/0p25/oper/"

[collections.grib.azure]
account = "ai4edataeuwest"
container = "ecmwf"
token_url = "https://planetarycomputer.microsoft.com/api/sas/v1/token/ai4edataeuwest/ecmwf"
```

`[grib.fallback]` names a second source for a remote collection, either
`endpoint` and `bucket` or a `[grib.fallback.azure]` table with the fields
above. It must hold byte-identical files under the same keys, since an index
read from one source gives the byte ranges read from the other.

```toml
[collections.grib.fallback]
endpoint = "https://s3.eu-central-1.amazonaws.com"
bucket = "ecmwf-forecasts"
```

- Scans and reads use the first source. They use the fallback while the
  first backs off from throttling, and for a read the first failed through
  all its retries: throttled, no connection, timed out, a 5xx, or no valid
  SAS token. A missing file does not switch.
- After three failed attempts in a row the first source is down: reads skip
  it for 30 s, then one read at a time tries it until it answers. If it
  drops packets instead of refusing connections, the first few map requests
  still run into their deadline.
- Each source keeps its own request limit, back-off and metrics. The switch
  is logged as a WARN and every operation the fallback served counts in
  `storage_failovers_total{collection,store,fallback,reason}`, the reason
  `throttled` or `unreachable`.
- A mirror may get files later than the first source. While it does, steps
  it lacks appear once either source lists them.
- An index file rewritten in place is recognised by its size only.

`collections.d/ecmwf-ifs-azure.toml.disabled` reads ECMWF's IFS forecast from
Azure with AWS as the fallback.

With `level_types`, the collection id names a source, and the server
registers one view per enabled family once data for it is found:

| View | Fields | Vertical axis |
|---|---|---|
| `{id}-single` | surface, height above ground, MSL, named levels (tropopause, cloud ceiling, …) | none |
| `{id}-pressure` | isobaric (`pl`) | pressure, hPa |
| `{id}-model` | model, hybrid and sigma levels (`ml`) | level number |

Without it, one collection has no vertical axis and serves each short name
at one canonical level: the lowest height above ground up to 100 m, then
surface, then mean sea level. `/metrics` reports `grid_cache_*`,
`grib_message_cache_*` and `grib_point_index_cache_*` per source, their
evictions, admitted bytes and refusals, and, for the grid and message
caches, the misses of recently evicted keys (`*_ghost_hits_total`), and
`grib_point_fields_total` by `path`: `partial` through the point index,
`full` from a decoded grid. `grib_point_fetches_total` and
`grib_point_fetch_bytes_total` count the point path's GETs and bytes by
`mode`: `whole`, `prefix`, `range` or `continuation`.
`grib_prewarm_gets_total` and `grib_prewarm_bytes_total` count the
pre-warm's storage reads, `grib_prewarm_hits_total` the pre-warmed messages
a request then read, each at its first read;
`grib_read_ahead_{gets,bytes,hits}_total` the same for the map read-ahead,
a request that joined its GET counted as a read.

Runnable examples read public buckets
([`ecmwf-ifs`](../../collections.d/ecmwf-ifs.toml),
[`ecmwf-aifs`](../../collections.d/ecmwf-aifs.toml),
[`noaa-gfs`](../../collections.d/noaa-gfs.toml) with wgrib2) or committed
fixtures ([`split-levels`](../../testdata/grib-local/split-levels.toml),
[`derived-wind`](../../testdata/grib-arpege-wind/derived-wind.toml)).
`server --auto-collections <DIR>` serves `.grib2`/`.grb2` files that have
`.index` or `.idx` sidecars.

### Files found by name

`[grib.files]` serves a source without index files: one GRIB2 message per
file, one file per parameter, level and forecast step. `data_path` is the
base URL (or a local mirror), `run_hours` the runs and `max_runs`, required,
how many are kept. The settings of an indexed source (`endpoint`, `bucket`,
`azure`, `fallback`, `prefix_pattern`,
`index_*`, `data_suffix`, `filename_contains`, `parameters`,
`expected_steps`) do not go with it.

| Key | Meaning |
|---|---|
| `prefix_pattern`, `filename_template` | a file's directory and name: strftime codes of the run's date, `{run}` its two-digit hour, `{lead:3}` the step in hours with three digits (1 to 4), `{parameter}` a parameter's `file` |
| `leads` | the steps in hours: `"0/78/1,81/120/3"`, ranges as `first/last/every` |
| `run_window` | how far back runs are looked for; default `P2D` |
| `min_age` | a file unmodified this long is whole; default `PT10M`. A newer one is once two more polls find it unchanged |
| `run_grace` | after its first file, how long a run waits for missing ones before it is served without them; default `PT30M`. Set it past the producer's upload time. A run uploaded before the server started counts from its first file's `Last-Modified`. Give a parameter only the `leads` it is published at: every run waits this long for a file that never comes |
| `listings` | default `true`: read the server's directory listings where it has them; `false`: one HEAD per file |
| `[[grib.files.parameters]]` | what is served; nothing else is looked for |
| `[grib.files.mesh]` | for an unstructured grid: `longitude` and `latitude`, what `{parameter}` stands for in the files of the cell centres; `lead`, their step, default 0; `step`, the spacing in degrees of the grid served |

A parameter has `file`, the text `{parameter}` stands for, which may span
directories; `name`, the name served, default `file`; `levels`, one file
each, with `{level}` or `{level:4}` in `file`; and `leads` of its own where
they differ, as for an accumulation with no file at step 0. ECMWF's short
names as `name` (`2t`, `10u`, `msl`) give the built-in styles and pair the
derived wind and humidity.

- The level, unit and statistic come from the header of one file per
  parameter and level, never from the name. A file of several messages, or
  two entries of one name at one level, is left out with a WARN.
- Levels of one `name` may have different `leads`, in entries of their own.
  At a step that has only some of the levels, a map at another is nodata and
  EDR answers null. The same goes for a file its run was published without,
  until it comes. A file that could not be looked up or read is an error.
- Files are looked up in the server's directory listings (Apache's and
  nginx's "Index of" pages): a poll reads one page per run not out yet, and
  one per directory when a run appears. One HEAD per poll checks a page
  against the file. A server without listings, or whose listing disagrees
  with its files, gets a HEAD per file instead, as a local mirror does; the
  log says so. An HTTP host gets at most 8 requests at once.
- Apache rounds the sizes it lists. The engine takes such a size as the most
  the file can hold and reads the file with one GET all the same; one file
  per parameter and level gets a HEAD for its exact size. A file replaced
  within a minute by one of the same rounded size is not noticed.
- There is no catalog snapshot: a restart looks the kept runs up again.
  Measured on 2026-12-30, from start to ready:

  | Source | Files | Pages | Listings | HEADs |
  |---|---|---|---|---|
  | MSC GDPS, surface and three levels | 1052 | 81 | 13 s | 38 s |
  | MSC GDPS, surface and nine levels | 4211 | 81 | 14 s | 142 s |
  | DWD ICON-EU | 453 | 13 | 3 s | 22 s |

[`msc-gdps-http`](../../collections.d/msc-gdps-http.toml.disabled) serves
the Canadian GDPS from the MSC Datamart this way.

### Files announced over WIS2

`[grib.wis2]` next to `[grib.files]` subscribes to the producer's WIS2
notifications. Each names a file as it is published, with its size, so a
forecast step is served seconds after the last of its files is announced,
without a request for any of them.

| Key | Default | Meaning |
|---|---|---|
| `topics` | required | topic filters, such as `cache/a/wis2/ca-eccc-msc/data/core/weather/prediction/forecast/medium-range/deterministic/global` |
| `download_allowlist` | none | what the notifications' links begin with, `https://…/`, where that is not `data_path`. A link beginning with neither is ignored |
| `stale_after` | `PT24H` | time without a notification of one of the source's files before `/health` reports `degraded`. Longer than the pause between two runs' uploads |
| `broker`, `username`, `password`, `password_env`, `client_id_prefix`, `session_expiry_secs`, `keep_alive_secs`, `dedup_window`, `degrade_after_secs` | as for `[bufr.wis2]` | the broker session |

- An unknown key is a load error, as is the table without `[grib.files]`.
- A notification only chooses among the files `[grib.files]` describes. The
  file is read below `data_path`, never from the host the link names, so
  `data_path` must hold the files the links name.
- A run is served step by step, each step once every parameter that has it
  is there. Until the run is whole, the run before it is kept on top of
  `max_runs`. Without `[grib.wis2]` a run is served once it is whole.
- The polls go on, and fill in what was not announced: a file of a step that
  a later whole step has passed, everything missing `run_grace` after the
  run's first file, and all of a run that began while the server was not
  subscribed. A run announced from its start costs them no request but one
  per poll for its first file until it appears. One is made whenever the
  subscription comes up.
- An announced file does not wait for a poll, nor for the server's directory
  listing. A listing that rounds sizes agrees with the exact size announced,
  so the file is not read again.
- `/metrics` has the `wis2_*` families under the source's id.

`collections.d/msc-gdps-wis2.toml.disabled` is the example.

### Unstructured grids

ICON's own grid is a list of triangular cells (GRIB2 template 3.101), and a
field names it without saying where the cells are. `[grib.files.mesh]` names
the two files that do:

```toml
[grib.files.mesh]
longitude = "CLON"
latitude = "CLAT"
step = 0.0625
```

- Each field is interpolated onto a regular grid of `step` degrees, linearly
  between the three cell centres round each node. Maps, tiles and EDR read
  that grid. Choose `step` near the cells' own spacing.
- Precipitation and cloud are interpolated like everything else: a value
  lies between its three cells' and may not equal any of them.
- The two files are read once per grid, however many runs are on it. For
  ICON-EU's 768 608 cells that takes 1 to 2 s and holds 21 MB
  (`grib_unstructured_grid_bytes`): 20 B per node served, at most 16.8
  million nodes.
- A run waits until its grid is loaded. A field on another grid is left out
  with a WARN.
- Every read decodes a field whole; there is no point index.

[`dwd-icon-eu-http`](../../collections.d/dwd-icon-eu-http.toml.disabled)
serves ICON-EU from DWD's open data server this way, and
[`dwd-icon-global-http`](../../collections.d/dwd-icon-global-http.toml.disabled)
the global ICON: 2 949 120 cells on 2880 × 1441 nodes, 83 MB, loaded in 5 s.

## Limits

- GRIB2 on regular lat/lon grids (template 3.0), and unstructured grids
  (3.101) for a source with `[grib.files.mesh]`. Gaussian, rotated and
  projected grids and staggered scan modes are rejected.
- Packing: simple (5.0), complex (5.2, 5.3), CCSDS (5.42), run-length
  (5.200), JPEG 2000 (5.40, decoded whole for every read). PNG (5.41) and
  others are not supported.
- A grid of more than 64 million nodes (a global 0.1° field has 6.5
  million) is undecodable, as is a message whose Section 5 value count
  does not fill its grid and bitmap, whose JPEG 2000
  image is not the size of the field, whose CCSDS coding is not one
  libaec's encoder writes (block size 8, 16, 32 or 64, an RSI of 1 to 4096
  blocks), or whose run lengths do not fill the field. A message that
  fails to decode answers that error again, neither fetched nor decoded,
  for 10 minutes; the next read after that decodes it again, so a file
  fixed in place is served then. A source remembers up to 4096 of them.
- The engine never builds indexes: a data file without a sidecar is not
  seen. Forecast steps are whole hours. An index is read once per path, so
  a file rewritten in place under the same name is not picked up.
- An index file over 16 MiB is not read until it is listed with another
  size or time; a WARN names the first such file and counts the others. The
  largest public one seen, a step of ECMWF's 0.25° ensemble, is 2.1 MB. A
  message longer than 1 GiB is never fetched: an ECMWF index entry naming
  one is left out with a WARN, a wgrib2 index is skipped.
- An index file is catalogued at one forecast step. In an ECMWF index a
  range such as `"0-24"` is its end. A file whose lines give different steps
  is catalogued at the step of more than half of them; the others are left
  out, and an INFO line counts them. ECMWF's 0 h files are such: they hold
  placeholders of the 3-hour extremes `mx2t3` and `mn2t3` at step 3, whose
  fields come from the 3 h file. A maximum or minimum of the file's own step
  0, such as the gust `10fg`, is a placeholder of zeros too and is left out:
  it is served from the first forecast step on. A file is skipped with a WARN naming it, at
  every scan that lists it, when no step has more than half of its lines,
  when its name (`…-6h-oper-fc.index`) gives another step than most of its
  lines, or when a step cannot be read. ECMWF's ensemble folders (`enfo`,
  `waef`) hold files that are skipped: the probabilities and ensemble means
  `…-240h-enfo-ep` and `…-360h-enfo-ep` carry every step in one file and are not served. Set `filename_contains`,
  such as `"-enfo-ef"`, to leave them out without the warning.
- Without `max_runs` or `time_window` no run is evicted. A parameter
  dropped from later runs stays listed until its last run is evicted.
  A run once judged finished stays so until a newer run appears: steps
  that arrive after a pause of 30 minutes or more no longer keep the run
  they replace. A sync that rewrites every file on each pass, such as
  `rsync -r` without `-t` or a `cp` cron job, never lets the newest run
  finish, so the collection keeps one extra run for good, always the one
  just below the newest. Copy with `rsync -t` or `-a`, which keep
  modification times, or move finished files into place by rename.
- Soil, isentropic, isothermal (HRRR `263 K level`) and fractional levels belong to no level view; model
  levels are not converted to height or pressure.
- wgrib2 accumulations and averages over a window of whole hours or days
  are keyed by its duration in hours (`APCP_acc_6h`, `DSWRF_avg_6h`) at the
  window end, not divided by its length. wgrib2 prints a window whose start
  and length are both whole days in days, so GFS's run total `0-16 day acc
  fcst` is `APCP_acc_384h`. Records over windows in other units (minutes,
  months) or of no length are skipped. A key repeated in one index serves its first record and logs one
  summary warning per scan.
- No EDR `locations` query. An area is answered at native resolution, up
  to 1 000 000 values (steps × levels × cells × parameters), else a 400. An
  area or cube bbox crossing the antimeridian (west > east) is a 400: query
  each side of 180° separately. A regional grid stored across it answers
  both sides, east of 180° by western longitudes, and a trajectory reads
  through it.

## Testing

```bash
cargo test -p engine-grib
cargo test -p server --test grib_cube_edr --test grib_parameter_times
cargo test -p engine-grib -- --ignored --nocapture  # latency replays, timings
cargo run --release -p engine-grib --example bench_grid_cache  # grid memory
```

- `testdata/grib-local`: one global 0.25° ECMWF message (specific humidity
  at 150 hPa) with its JSON-lines index.
- `testdata/ecmwf-open-data`: real indexes of IFS, AIFS, the wave model and
  the ensembles, without their data files (ECMWF open data, CC-BY-4.0).
- `testdata/gfs`, `testdata/hrrr`, `testdata/hrrr-subhourly`: real GFS and
  HRRR wgrib2 sidecars only.
- `testdata/grib-arpege-wind`: a Météo-France ARPEGE subset with 10 m u/v
  and native speed and direction, to check derived wind.
- `src/test_support` builds synthetic messages.

Building needs CMake, a C compiler and libclang: `libaec-sys` compiles
libaec for CCSDS unpacking. Contributor notes: [CLAUDE.md](CLAUDE.md).
