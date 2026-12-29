# api-edr

OGC API - Environmental Data Retrieval (EDR) 1.2 for MeteoCore, mounted at
`/edr`. This page is also the EDR support-status page: which conformance
classes, query types, parameters and engines are supported, and what is not.

## What it solves

Weather data comes as model grids, radar volumes and composites, satellite
scans and station observations, each in its own format. Clients want to ask
the same simple questions of all of it: the forecast at a point, the
observations inside a polygon, the values along a flight path. This crate
answers those questions as standard EDR queries over every collection whose
engine implements `EdrEngine`, and encodes the answer as CoverageJSON, EDR
GeoJSON, CSV, a PNG plot or an HTML page.

## How it works

- `api_edr::router` builds an axum router that the server nests at `/edr`.
  Its state is a registry of `EdrEngine`s keyed by collection id, swapped
  atomically on reload.
- Engines return domain types; this crate validates the request, picks the
  output format and encodes the result. CoverageJSON is built in
  `src/response.rs`, EDR GeoJSON in `src/geojson.rs`, CSV in `src/csv.rs`,
  HTML pages in `src/html.rs`, and PNG plots through `ds-render`.
- Engines are synchronous. Every data query runs on the shared query runtime
  of `ds-executor`, never on an HTTP worker: one running query per runtime
  worker (2 to 8, from the CPU count), 32 more waiting, and a 30-second
  deadline that includes the wait. A full queue answers 503 at once; a
  missed deadline answers 504. Radar cross-sections run on the same
  runtime's blocking pool. Response bodies are encoded there too, PNG
  plots included, and all but the plots under the response memory budget
  (see [Responses and limits](#responses-and-limits)).
- `params::query_formats` is the one list of formats each query offers. The
  handlers negotiate over it and `data_queries` advertises it, so the two
  agree.
- Collection search, the landing and catalog HTML, conditional GET and HTML
  error pages come from `api-common`. `items` reuses the Features API's
  parsing, GeoJSON encoding and paging links from `api-features`.

## Conformance classes

`/edr/conformance` declares each class as EDR 1.2
(`https://www.opengis.net/spec/ogcapi-edr-1/1.2/conf/<class>`) and, except
`instances`, also as EDR 1.1
(`http://www.opengis.net/spec/ogcapi-edr-1/1.1/conf/<class>`).

| Class | What backs it |
|---|---|
| `core` | landing page, conformance, `/api`, the data queries |
| `collections` | `/collections` and `/collections/{id}` with `data_queries` |
| `queries` | the query types below; each collection's `data_queries` lists its own |
| `instances` (1.2 only) | forecast model runs, see [Instances](#instances) |
| `json` | JSON metadata documents |
| `geojson` | `/locations`, `items`, and point queries on station collections, as `application/geo+json` |
| `edr-geojson` | those bodies carry the `edrProperties` members (`datetime`, `parameter-name`, `label`, `edrqueryendpoint`) on every feature |
| `covjson` | every coverage, sent as `application/vnd.cov+json` and valid against `schemas/coveragejson.json` |
| `html` | every metadata resource and every data query negotiates HTML |
| `oas30` | `/edr/api`, sent as `application/vnd.oai.openapi+json;version=3.0`; Swagger UI at `/edr/api/docs` |

Also declared: OGC API - Common Part 1 (`core`, `landing-page`, `oas30`) and
Part 2 (`collections`, `json`, `html`). `/edr/conformance` also lists Common
Part 1 `core` and Part 2 `collections` with `https://` URIs, the form EDR
1.2 names. Common Part 4 `searchable-collections` is not declared; see the
[Common Parts 1–4 matrix](../../docs/ogc-api-common-matrix.md).

## Endpoints

| Route | Answers |
|---|---|
| `/`, `/conformance` | landing page, conformance |
| `/api`, `/api/docs` | OpenAPI 3.0 document, Swagger UI (assets embedded, no CDN). `/api` takes only `f`: another parameter, or `f` given twice, is a 400. When the request's base URL has a path, a `base_url` path or a proxy's `X-Forwarded-Prefix` under `trust_proxy_headers`, it is the document's `servers` (#1403) |
| `/collections`, `/collections/{id}` | catalog with Common search and paging ([api-common](../api-common/README.md)), collection document; WIS2 topic `themes`, configured or from a WIS2 subscription, and WCMP2 `describedby` links, configured or learned from WIS2 notifications (#1356) |
| `/collections/{id}/locations` | GeoJSON list of named locations |
| `/collections/{id}/locations/{locId}` | data at one location, or at a comma-separated list |
| `/collections/{id}/{position,area,radius,trajectory,cube}` | data queries |
| `/collections/{id}/items`, `/items/{itemId}` | the collection's features |
| `/collections/{id}/instances`, `/instances/{instanceId}` | model runs |
| `/collections/{id}/instances/{instanceId}/{position,area,radius,cube,trajectory}` | data queries against one run |

A query type the collection's engine does not support has no resource: its
route answers 404 and `/api` omits the path.

## Query types

| Query | Input | Result |
|---|---|---|
| `locations` | the location id in the path | the location's data; see [Location lists](#location-lists) |
| `position` | WKT `POINT` or `MULTIPOINT` (at most 64 points, 16 KiB of coordinates, 256 points × `datetime` instants) | a series or profile per point; a MULTIPOINT is flattened into one CoverageCollection, a point [outside the area](#outside-the-area) null in it |
| `area` | WKT `POLYGON` (holes allowed) or `west,south,east,north` | a grid over the polygon's bbox with cells outside it null and a `t` axis of the steps served, or the stations inside it |
| `radius` | `POINT` + `within` + `within-units` (`km`, `m`, `mi`; at most 1000 km) | the area query over a 64-vertex geodesic circle; a circle containing a pole or crossing the antimeridian is a 400 |
| `trajectory` | WKT `LINESTRING`, `LINESTRING Z`, `M` or `ZM` | values along the path, or a radar cross-section; see [Trajectory](#trajectory) |
| `cube` | `bbox` (required) and optional `z` | a grid with `t`, `z`, `y`, `x` axes (no `z` on a station grid); see [Cube](#cube) |
| `items` | `bbox`, `datetime`, `limit`, `offset` | GeoJSON features; see [Items](#items) |
| `instances` | none | model runs; see [Instances](#instances) |

All coordinates are CRS84 (longitude, latitude), finite and in range.
Coverage domain types: `Point`, `PointSeries`, `Grid` (optional `t` and `z`
axes), `VerticalProfile`, `Section` and `Trajectory`, alone or in a
`CoverageCollection`.

An `area` or `radius` grid from a collection with time always has a `t`
axis listing the steps it served: every step of an interval, the step at
an instant, or the step or steps it serves without `datetime`, even when
that is one step. Without `datetime`, GRIB, NetCDF, the station grid, the
nowcast and period products serve one step, the latest; GeoTIFF, ODIM composites,
QueryData, Zarr and Satellite serve every step they hold, of the newest
run where they hold runs. Its ranges are therefore always `[t, y, x]`, or
`[t, z, y, x]` with levels, and one step is `[1, ny, nx]`: the layout of
any number of steps, and the cube's. Every engine that answers `area` with
a grid has a time dimension, since its files, scans or runs are timed; a
grid without `t` would come only from a collection without time.

### Output formats

| Query | Formats, default first |
|---|---|
| `locations`, `position` on a station collection | CoverageJSON, GeoJSON, PNG, CSV, HTML |
| `locations`, `position` elsewhere | CoverageJSON, PNG, HTML |
| `radius` on a station collection | CoverageJSON, GeoJSON, CSV, HTML |
| `area` on a station collection | CoverageJSON, CSV, HTML |
| `trajectory` as a radar cross-section | CoverageJSON, PNG, HTML |
| any other data query | CoverageJSON, HTML |
| `/locations` list, `items` | GeoJSON, HTML |

A station collection is one whose engine answers time series at its listed
locations (`EdrEngine::serves_station_series`: CSV, BUFR, PostGIS stations).

- **Choosing.** `f` names a format case-insensitively, or its media type:
  `application/vnd.cov+json` (EDR 1.1's `application/prs.coverage+json` is
  accepted too), `application/geo+json`, `image/png`, `text/csv`,
  `text/html`. A format the query does not offer is a 400 naming the ones it
  does. Without `f`, `Accept` chooses by q-value, ties going to the order
  above; wildcards and `application/json` keep the default, and nothing
  acceptable falls back to it instead of a 406. A browser therefore gets the
  HTML page. When `Accept` chose among several offered formats, the
  response carries `Vary: Accept`.
- **EDR GeoJSON.** One feature per station: its `Point`, the location id,
  the `edrProperties` members, a `time` array and one array per parameter
  aligned with it. A parameter named like one of those members cannot be
  encoded and is a 400.
- **CSV.** One long-form layout, a row per location, time and parameter:
  `location_id,label,longitude,latitude,datetime,parameter,value,unit`.
  UTF-8, CRLF, RFC 4180 quoting, sent as
  `text/csv; charset=utf-8; header=present`. A missing value is an empty
  field. A value is the CoverageJSON's text, at its range's precision
  (see Value precision below). A text cell a spreadsheet would read as a
  formula gets a leading `'` (OWASP CSV injection guidance). A body over
  64 MiB is a 400.
- **PNG.** A time-series or profile plot (`width` × `height`, default
  800 × 600), or for a radar cross-section one heatmap panel per parameter.
  Each panel uses its parameter's own default map style, the one the WMS
  layer `<collection>/<parameter>` and Maps/Tiles `parameter-name` use.
  A parameter without a style of its own uses the collection's default.
  A location list has no PNG.

  A vertical profile has two plots. Up to six times are overlaid lines: the
  value along x, the level along y. More times at one point, on more than
  one level, are a time-height section: one heatmap panel per parameter,
  time (UTC) along x, the level along y and the value as colour, in the
  same styles as a cross-section's panels. In both, pressure and model
  levels grow downwards and other vertical axes upwards. Each profile is
  drawn on its own levels, never interpolated: a cell reaches midway to the
  next level and the next time, so a missing time is covered by its
  neighbours, and levels a profile does not reach stay white. Without
  `height` the image grows with the parameters, as a cross-section does. A
  section whose panels do not fit the `height`, and the profiles of several
  points, are drawn as lines. The CoverageJSON is one `VerticalProfile`
  per time either way; where the collection offers `cube`, a `bbox` around
  one grid cell's centre gives the same series as one `Grid`, one array
  `[t, z, y, x]` per parameter, with the cell's own values.

### Location lists

`/locations/{locId}` takes a comma-separated list of ids; `%2C` is a comma
inside an id. The handler queries each id in turn through the engine's
location query, so every engine that serves `locations` supports lists and
advertises `multiple_locations: true`. A list is one CoverageCollection in
request order (on a station collection also one GeoJSON FeatureCollection or
one CSV table). Limits: 64 ids, 256 ids × `datetime` instants, 1 million
values. An unknown id is a 404 for the whole list; an id without data
contributes nothing, and a list where no id has data is a 204.

### Trajectory

- **Along a path** (GRIB, QueryData, Zarr, NetCDF). `ds_core::trajectory`
  densifies the path along great circles to about one sample per source
  cell (at most 2000 samples), and each engine samples it like its position
  query. `M` is Unix epoch seconds, interpolated along the path; each sample
  takes the selected run's nearest timestep, and a vertex time outside the
  time axis is a 400. `Z` is a level in the collection's vertical coordinate
  and snaps to the nearest advertised level; a level outside the advertised
  range is a 400, and a collection without levels ignores it. `z` with a Z
  or ZM path, and `datetime` with an M or ZM path, are 400s. A 2-D or Z
  path gives one `Trajectory` coverage per timestep; on a collection with
  levels, a 2-D or M path gives one per `z` level. The response is capped
  at 250 000 nodes and 1 million values.
- **Radar cross-section** (ODIM PVOL sites). A 2-D `LINESTRING` becomes a
  vertical `Section` whose domain carries the `meteocore:beamCoverage`
  foreign member (the lowest beam's height per node). `z` selects sweeps by
  elevation angle.
- `MULTILINESTRING` is not supported.

### Cube

GRIB pressure and model-level views offer `cube`, and so do NetCDF
collections and station grids; a collection without levels (a station grid,
a NetCDF surface family) answers a `t`, `y`, `x` grid. Parameters: `bbox`
(four numbers, or six whose vertical pair is a `z` interval that an explicit
`z` overrides), `z`, `datetime`, `parameter-name`, `resolution-x`/`-y`/`-z`,
`crs`, `f` and `limit`; any other or repeated parameter is a 400. Without
`z` every level is returned. `resolution-*` is a count of evenly spaced
positions from edge to edge, each taking the nearest native value (0 or
absent is native; at most 1 000 000). A NetCDF grid is rarely aligned with
CRS84, so its native cells are those of its area query, at the source's
mean cell size but never coarsened, and every cell or position is sampled
bilinearly, as its position query samples a point; its `resolution-z` too
takes the nearest level. A cube's `x` runs on past 180 across the
antimeridian, as an area's does (see
[Responses and limits](#responses-and-limits)). `resolution-z` on a collection without levels is
a 400. A `datetime` list joins one cube per instant along `t`. The response
is capped at 1 million values.

### Items

`items` serves the collection's `FeatureEngine`, for EDR collections whose
engine has one (CSV, BUFR, PostGIS stations, nowcast), whether or not the
collection also lists `features`. Filtering is the Features API's: `bbox` in
CRS84 (`west > east` crosses the antimeridian) and `datetime` as an instant
or interval, blank as absent, a 400 on features without time; see the
[Features engine matrix](../api-features/README.md#per-engine-matrix).
`limit` defaults to 10 and is clamped to 10 000; `offset` pages. Only
`bbox`, `datetime`, `limit`, `offset` and `f` are accepted, and
`/items/{itemId}` takes only `f`. Every feature gains the `edrProperties`
members: a station item points at its `/locations/{locId}` query, a nowcast
cell at a radius query over the motion field sized to the cell. As in the
Features API, a feature without a `title` property gets its engine's label
as one, such as a nowcast cell's `Rank 2 · very severe · max 52 dBZ`.
Features' `related` links are left out: `edrqueryendpoint` already names
the item's data.

### Instances

Forecast engines (GRIB, QueryData, Zarr, NetCDF, and nowcast generations)
expose each model run as an instance. The id is the run's reference time in
RFC 3339 UTC, for example `2026-06-07T06:00:00Z`; links carry the colons
unencoded. `{instanceId}` also accepts any RFC 3339 offset of the same
instant and the compact `20260607T0600Z` form. An id that does not parse is
a 400 and an unknown run a 404. A collection without runs answers
`/instances` with an empty list and every `/instances/{instanceId}` path
with a 404.

- The list runs newest first. Up to 500 runs are listed whole; a longer run
  axis pages 100 runs at a time. `limit` (1–500, larger values clamped) and
  `offset` page any list; `offset` without `limit`, or any parameter other
  than these and `f`, is a 400. A page carries `numberMatched`,
  `numberReturned` and `next`/`prev` links.
- The runs listed are those the engine retains. A GRIB collection with
  `max_runs` lists one more while its newest run is still publishing, so
  the run that covers the rest of the horizon stays an instance until no
  new index file of the new run has been seen for 30 minutes.
- An instance document has its collection's title and description and the
  run's own extent. A query under `/instances/{instanceId}/` reads that
  run; the same query without an instance path reads the latest run.
- A run serves the collection's `position`, `area`, `radius`, `cube` and
  `trajectory`, each where the collection offers it, and reads that run
  alone: a `datetime` with no step of the run is a 404 and an `M` path
  vertex time outside it a 400, where the collection's query may read
  another run. No engine with model runs has named locations, so a run has
  no `locations`; `items` are the collection's features, never a run's.
- The run axis is not advertised as an `extent.custom` dimension, and data
  queries take no `reference_time` parameter: select a run by its instance
  path.
- A Zarr run is listed once its reference time is in the store version the
  engine last read, with every lead of the lead axis. Steps the store has
  not written yet are null; dynamical.org's materialized Icechunk stores
  publish only finished runs. See
  [engine-zarr](../engine-zarr/README.md#what-it-serves).

## Parameters

| Parameter | Notes |
|---|---|
| `coords` | WKT for the query type, CRS84. A `POLYGON` is read as Simple Feature Access - Part 1 writes WKT: the keyword in any case, whitespace optional between tokens, so `POLYGON ((…), (…))` is `POLYGON((…),(…))` |
| `datetime` | RFC 3339 instant, `start/end`, `../end`, `start/..`, the dots optional (`/end`, `start/`); blank is absent, here, on `/locations` and on `items`; a list `T1,T2,…` of up to 16 instants; a repeating interval `Rn/start/duration` (`n` from 1 to 16 instants; the duration in weeks, days, hours, minutes or whole seconds, never years or months). Each listed instant is queried as if it were requested alone, and the answers merge along `t` (at most 1 million values together); an instant without data contributes nothing, and none with data is a 404. In an `area` or `radius` of a station collection, stations at identical coordinates are not merged: each has one coverage per instant it has data at, `numberMatched` counting each, since a coverage does not say which station it is; an interval answers one coverage per station there. Up to 4 instants are queried at once, each past the first in an EDR query slot no other query holds or waits for, and never the last free one: an idle server whose EDR admits `n` queries (as many as its CPUs, 2 to 8) queries up to `n` − 1 of them at once, at most 4, so one admitting two, like a busy one, queries them one at a time. Whatever order the answers arrive in, the response, its ETag and its errors are those of querying the instants in turn: the first instant's error, or the budget's 400 at the instant that passes it. An error waits for the instants already running beside it, so the list is a 504 if one of them runs past the deadline. An instant refused with a 503 `ServerBusy` while others of the list ran, for memory or for a store read that failed after its retries, is queried again after them, one at a time, when the time left before the deadline covers the time its refusal took; otherwise the refusal is the answer. So a list that fits one instant at a time is not refused for running them together. Past the deadline no instant starts, and the list is a 504. An interval that ends before it starts is a 400 |
| `parameter-name` | comma-separated, case-insensitive, a repeated name counted once; the exact spelling wins where two names differ only in case. The answer names each parameter as the collection advertises it. An unknown name is a 400 listing the valid ones, derived parameters included, on every engine and query type, never a range of nulls or an answer without it; the HTML error page offers each as a link. Absent or blank means every parameter. On an ODIM PVOL site the valid names are the site's advertised quantities and any other the selected volumes carry; a valid one that a selected volume lacks reads null there. A Satellite RGB composite is a 400 that names its bands |
| `z` | a level, a list, `min/max`, `../max`, `min/..` or `Rn/min/step`; at most 1000 levels. Engines keep the levels they have, and none kept is a 400. The levels kept come back in the order the collection's `extent.vertical` lists them, each once, whatever the order or repeats in a list or the direction of an `Rn/min/step`, so a `z` axis is monotonic: bottom first on GRIB and NetCDF (the largest pressure or model level first), lowest sweep first on ODIM PVOL. Absent means every level, in the same order. A collection without a vertical extent ignores a well-formed `z`; a malformed one is always a 400. On ODIM PVOL sites `z` is an elevation angle matched within 0.05° |
| `within`, `within-units` | radius only: `km`, `m` or `mi`, at most 1000 km |
| `bbox` | `cube`, `/locations` and `items`: four or six numbers in CRS84; `/locations` and `items` ignore the heights |
| `resolution-x`/`-y`/`-z` | cube only |
| `crs` | every data query: CRS84 only (`CRS84`, `OGC:CRS84` or the OGC URI); anything else is a 400 |
| `f` | see [Output formats](#output-formats); metadata resources take `json` or `html` |
| `limit` | 1 to 10 000, larger values clamped, anything else a 400. On a data query it keeps the first top-level coverages (absent keeps all); PNG and HTML ignore it. On `/locations` it pages the list; absent returns the complete inventory |
| `offset` | pages `/locations` and `/instances` (only with `limit`) and `items` |
| `width`, `height` | PNG size, clamped to 160–2000 × 120–2000 px; 800 × 600 by default. A PNG stacks one panel per parameter. Without `height` the image keeps 600 px up to 3 parameters and has 160 px per parameter from 4: line charts, cross-sections and time-height sections alike. Past 2000 px the panels get lower instead, down to 61 px (line chart) or 64 px (section). A `height` with less for each panel, or more than 32 parameters (31 in a cross-section), is a 400 asking for a larger `height` or fewer in `parameter-name`; a time-height section that does not fit is drawn as lines where those do. The HTML page leaves out a chart that would be that 400 |

A query parameter a route does not take is a 400 naming it and the ones it
takes, on every route but the Swagger UI page and its files; names are
case-sensitive, and the check runs before any other. `width` and `height`
are taken by `position`, `locations/{locationId}` and `trajectory`, the
queries that can be a PNG. `/api` lists every operation's parameters.
Metadata resources take `f`, and `/collections` its search parameters too.

`/locations` takes only `limit`, `offset`, `bbox`, `datetime` and `f`. Its
`datetime` keeps the locations with an observation in the window, which
only CSV, BUFR and ODIM PVOL sites can answer; other engines answer a 400.

## Outside the area

One rule for every engine (#809, `ds_core::footprint`): a query whose whole
geometry lies outside the collection's area is a 404 `NotFound`, whose
description says so. A query partly inside is a 200.

| Query | 404 | 200 |
|---|---|---|
| `position`, one point | the point is outside | the point is inside, its values null where the data is missing |
| `position`, `MULTIPOINT` | every point is outside | any point is inside; the others are series of nulls in input order, and count towards `limit` |
| `area`, `radius`, `cube` | the shape does not touch the area | it touches the area; cells outside are null |
| `trajectory` along a path | every sample is outside | any sample is inside; the others are null |

What the area is, per engine:

| Engine | Area |
|---|---|
| QueryData, NetCDF, Zarr, Station grid, Period, Satellite | the grid's cells on its own projection, half a cell past the outer cell centres. A projected grid leaves the corners of its CRS84 bbox empty: a query there is a 404 |
| GeoTIFF, ODIM composite | the raster's pixels. A series over frames of different grids is a 404 when none of them holds the point |
| GRIB | the nodes' box and, as its maps draw, one cell past the last column and row for `position` and `trajectory`; half a cell around the outer nodes for `area`, `radius` and `cube` |
| ODIM PVOL site | the radar's coverage circle for `position` and `trajectory`. Two exceptions: `area` and `radius` keep a station's rule, a 404 unless the antenna is inside, and a position inside the circle that no sweep asked for measured is a 404 |
| Nowcast | the motion grid (`area` and `radius` only) |
| CSV | no grid: an `area` or `radius` holding no station with data is a 404 |
| BUFR, PostGIS stations | no grid: `position` is the nearest station within 25 km (`position_radius_km` on BUFR), a 404 when there is none. In a `MULTIPOINT` a point without a station is left out, since each coverage is its station's. An `area` or `radius` holding no station is a 200 with an empty `CoverageCollection` |
| PostGIS events | no grid: an `area` or `radius` holding no event is a 200 with an empty `CoverageCollection` |

WMS GetFeatureInfo reads through the position query and does not pass the 404
on: a pixel off the grid is still a 200 naming no data.

## Responses and limits

- **Errors.** JSON errors are `{code, description}`. A request that asked for
  HTML (`f=html`, or `Accept` ranking `text/html` first) gets the error as a
  page with the same status; both carry `Vary: accept`. 500s carry no details. `/api` lists every
  status each operation answers: 304, 400, 404 and 500, plus 503 and 504 on
  data queries, `/locations` and `items`, and 204 on `/locations/{locId}`.
  An engine's error answers by its class (`ds_core::error::ErrorClass`), as
  in every API, on every route that calls an engine, the `/locations`
  inventory included: 400, 404, 503 `ServerBusy`, 503 `SourceUnavailable`,
  or 500; a query past its deadline is EDR's 504, where the render APIs
  answer 503. So is a PostGIS statement the database cancels for its
  `statement_timeout`, and one still running at the deadline, which the
  engine then cancels in the database; a PostGIS query before a metadata
  refresh has checked the tables is a 503 `ServerBusy`. An inventory the
  engine reports not found, as an ODIM PVOL site not in the network
  catalog yet, is an empty `/locations` list, and each of its location ids
  a 404.
- **Outside the collection's area.** A query is a 404 `NotFound` only when
  its whole geometry lies outside the area; one partly inside is a 200 with
  nulls outside. The area is the engine's own grid or coverage circle, not
  the bbox around it; see [Outside the area](#outside-the-area).
- **A collection without data yet.** A GRIB or NetCDF collection whose
  source holds no file yet (a fresh source, a store unreachable since the
  start, a mistyped prefix), or a Zarr store whose time axis is still
  empty, answers every data query, position, area, radius, trajectory and
  cube, with 404 `NotFound` and the description `No data available yet`,
  a `datetime` list included; so would QueryData,
  which does not start without a file. It is not logged: the collection's
  health reports the condition.
- **Upstream throttling.** An object store that keeps answering 429, 502,
  503 or 504 through all of its retries fails the query with 503
  `SourceUnavailable` and `Retry-After: 10`, whose description names no
  upstream. The server logs the whole error, the upstream's status
  included, at WARN. S3 stores retry ten times, backing off from 0.5 s to
  4 s, about 13 s in all at the median; a query that reaches its 30-second
  deadline first answers 504. GRIB, NetCDF, Zarr, Satellite, ODIM
  composite and GeoTIFF reads answer this way, GRIB position and
  trajectory queries included, where a field that cannot be read for any
  other reason samples null. So does a GeoTIFF STAC asset host that
  answers a tile range, header read, HEAD or download with one of those
  statuses, a tile range after two retries. ODIM PVOL answers any remote
  read that keeps failing with 503 `ServerBusy` and `Retry-After: 1`, and
  so does a GeoTIFF or ODIM composite read that fails for another reason.
- **A local file changed in place.** Local files are to be replaced by
  rename. A QueryData run whose file has become shorter than it was when
  loaded answers every query that reads it with 503 `ServerBusy` and
  `Retry-After: 1`, checked before any value is read, and the next poll
  loads the changed file again. A GeoTIFF read past the new end of a local
  file shortened in place answers the same 503, until the next poll reads
  the file again.
- **Caching.** Every 200 carries `Cache-Control` and a weak ETag,
  `W/"…"`, one tag for the plain and the gzipped body, and
  `If-None-Match` gets a 304, compared weakly: `W/"x"` and `"x"` match each
  other. Metadata and open-ended queries get `public, max-age=60`; a data
  query whose closed `datetime` window ended at least an hour ago gets
  `public, max-age=86400`, unless a model run can still change the answer:
  a run is published before all its steps are in, and a later run covers
  times from its reference time on. So on a collection with runs, an
  `/instances/{instanceId}/…` query of the newest run, and a query without
  an instance whose window is open or ends at or after the newest run's
  reference time, stay `max-age=60`; an older run's, and a window ending
  before the newest run, keep the window's policy. `items` reads no run and
  keeps it too. A 304 repeats the 200's `Vary`, `accept-encoding` included,
  and states no `Content-Length`. A data query's ETag is hashed with its
  body, inside the query's slot.
- **Value budgets.** Most answers are capped at 1 million values
  (timesteps × levels × cells × parameters), BUFR and PostGIS at 500 000
  values per response. An answer of one coverage per item, a PostGIS
  events collection's area or radius (a `Point` per event) or a PostGIS
  stations or BUFR collection's (a `PointSeries` per station), is capped
  at 100 000 coverages (`MAX_AREA_POINT_COVERAGES`), about five 1
  million-value grid answers as CoverageJSON; the HTML page of an answer
  that large may not fit the response budget (see Response memory below).
  A station area counts the stations inside the polygon, with data in the
  window or not, before any observation is read. A Zarr position or
  MULTIPOINT answer past the cap (points × parameters × steps, a derived
  parameter counted as the one range it answers) is refused before any
  chunk is read. On most gridded engines, masking a polygon that is not a
  rectangle is also capped at 20 million cell × vertex tests. Over a cap
  is a 400 that says how to narrow the query.
- **Grid longitudes.** The `x` axis of every `area`, `radius` and `cube`
  answer ascends, as CoverageJSON requires of an axis whose reference
  system orders its values. It starts at the west side of the box asked
  for. An answer across the antimeridian runs on past 180 and is evenly
  spaced: `170,10,-170,20` is `172.5, 177.5, 182.5, 187.5` at 5°, and a
  whole-world box on a GRIB, GeoTIFF or native station-grid cube over
  160°E to 160°W is `160 … 200`. A value above 180 is that longitude less
  360. An answer that fits within ±180 is reported there, so
  `-180,10,-170,20` is negative on a source stored from 0 to 360 too.
  Requests take longitudes within ±180 only. A box that meets both ends of
  a grid across the antimeridian but leaves out its middle, such as
  `-160.2,62,162,64` on 160°E to 160°W: GRIB and a native station-grid cube
  return the cells at both ends in two runs with a gap, `-160, 160, 161,
  162` for the cube, which a valid axis allows; GeoTIFF returns the
  grid's own longitudes with the middle null; the engines that lay a new
  grid over the box return that box's cells, null off the source.
- **Area resolution.** An `area` or `radius` answer of QueryData, Zarr,
  ODIM composites, Satellite, NetCDF, station grids and period products is
  a CRS84 grid at
  the source's resolution (a projected grid's mean cell size in degrees)
  while it fits both budgets above, at any size: a whole 0.0625° model
  domain is 1360 × 640 cells. Past them the grid is coarsened by one
  factor on both axes to the largest that fits, and its domain carries
  `"meteocore:resolution": {"native": [dx, dy], "served": [dx, dy]}`, the
  cell sizes in degrees of `x` and `y`; at native resolution the member is
  absent. Only more timesteps × parameters than the budget, which not even
  one cell fits, is a 400. A `datetime` list gives each instant an equal
  share of the budget, so the instants share one grid, and a derived
  parameter's ranges count as the engine's own. The collection's
  `data_queries.area` and `.radius` descriptions say this too. GRIB and
  GeoTIFF answer their native cells and refuse past the budget. A grid
  coarser than native is sampled at its cell centres, not averaged. Up to
  256 × 256 cells, each centre is sampled exactly as a position query
  samples the point; a larger grid over a projected or curvilinear source
  places its cells through the map's coarse coordinate map, within 0.2
  source pixels of the exact place.
- **Response memory.** Every CoverageJSON, GeoJSON, CSV and HTML body, every
  `items` page and every `/locations` list is admitted by one process-wide budget,
  `[memory.caches] edr_response` (default 512 MiB). A body is charged for
  each buffer before it is allocated: CoverageJSON is serialised straight
  into it, CSV is counted first, and an HTML page is admitted once, before
  anything is built, for all it holds at once: its CoverageJSON and the
  document it lays out, parsed from that, at a bound counted from the
  CoverageJSON's structure, and the page at its estimated size. A refused
  page builds nothing, and one admitted is sure to finish, so two large
  pages at once are one page and one 503, never two documents and two
  503s. Once built, a page keeps only its own length of the estimate, an
  events page under half of it. A body stays charged until the client has
  read it or gone away. A body that does not fit is a 503 `ServerBusy`
  with `Retry-After: 1`. One that the budget could not hold even idle is a
  400 instead, not counted among the budget's rejected admissions, since
  no retry would admit it: an HTML page, refused before anything is built,
  says to request `f=CoverageJSON` or narrow the query; a CoverageJSON or
  GeoJSON body whose next buffer, beside the one it grows from, passes the
  budget, or a CSV body larger than it, to narrow the query or set
  `limit`; a `/locations` list is the 503 `ResponseLimit` its own cap
  answers. An area answer at the 1 M-value budget is about 9 MB
  of CoverageJSON and two to three times that as HTML, so the default
  holds about 57 of them in flight; an HTML page also holds its document,
  so far fewer pages fit. Size the budget for the largest
  bodies slow clients may hold at once. PNG plots are not counted. `/locations` lists are also
  capped at `MC_EDR_LOCATIONS_MAX_BYTES` (default 16 MiB) each: a list over
  it is a 503 `ResponseLimit` suggesting `limit`. A body is never
  truncated. `MC_EDR_LOCATIONS_MEMORY_MB` is retired: it is ignored, with a
  warning at startup.
- **Value precision.** Each range value is written in the shortest text
  that reads back as the same number at its source's precision (#1341).
  Values sampled from `f32` data are written as the shortest `f32` text,
  `10.531` rather than the `f64` widening `10.530998535156414`. So are
  values interpolated or unit-converted from them, and a derived parameter
  takes the coarsest precision of its inputs. Other values are written as
  the shortest `f64` text, as before. A value beyond `f32`'s range keeps its
  `f64` form. `dataType` is `float` for both. GeoJSON and CSV values are
  the CoverageJSON's text, and WMS GetFeatureInfo writes the same number.
  A `datetime` list's merged range takes the finer precision of its
  instants. Per engine:

  | Engine | Precision |
  |---|---|
  | GRIB | `f32`: every packing the engine reads decodes to `f32`; template 5.4 IEEE fields are not readable |
  | QueryData, NetCDF, ODIM composite and PVOL, BUFR, Station grid, Period | `f32`: QueryData stores `f32`, NetCDF decodes every stored type to `f32`, ODIM's raws are 8- or 16-bit or `f32`, BUFR's report store holds `f32` in display units, the analysis and window grids are `f32` |
  | Zarr, GeoTIFF | the array's or file's data type: `float32` is `f32`; `float64`, and integers, whose unpacked type is not stated, are `f64` |
  | CSV, PostGIS, Satellite, Nowcast | `f64` |

## Parameter metadata

`parameter_names` in a collection and `parameters` in CoverageJSON share one
set of builders and follow Requirement 7 of the Metocean EDR profile:

- `label` in `parameter_names` is at most 50 characters, cut with an
  ellipsis; CoverageJSON parameters leave `label` out and carry the full
  label as `observedProperty.label`. `description` is the full label plus
  its unit.
- The unit is the unit of the values served. GRIB, BUFR, Zarr and NetCDF
  convert values and unit from the source's: K → °C, Pa → hPa, kg m⁻² → mm,
  kg m⁻² s⁻¹ → mm/h, a proportion → %. Geopotential stays in m² s⁻²: its
  height is another quantity, a derived parameter. Zarr and NetCDF also
  serve CF's `1` as % when the `standard_name` is a fraction
  (`relative_humidity`, `…_area_fraction`). Other units are served as the
  source spells them. GRIB, Zarr and NetCDF maps draw the same converted
  values. QueryData takes each unit from the FMI parameter number, and gives
  none where the number has no known unit; its `parameter-name` also accepts
  a descriptor's short name, such as `2t` for `2 Metre Temperature (2t)`,
  keyed as asked. ODIM polar volumes give `1` for a dimensionless moment
  (`RHOHV`, `SQIH`, `SQIV`, `QIND`) and none for a class code. A station grid
  takes its source's units.
- `unit.symbol` is the QUDT unit when `ds_core::units` knows one, else
  UCUM-typed for a UCUM unit, else a plain string (`dBZ`, `gpm`).
- `observedProperty.id` is the NERC CF standard-name URI when the engine
  knows the name (Zarr and NetCDF from `standard_name`, BUFR's built-in
  parameters, derived wind, geopotential height, relative humidity and dew
  point), otherwise the engine's observed-property name.
- A parameter with its own time axis (satellite products, GRIB windows that
  some steps lack) carries its own `extent.temporal`.

Not covered: CF standard names on the other engines. Labels taken from
config or source files are served as given, tagged `en`, and are not
checked to be English.

### Derived wind

GRIB, QueryData, Zarr and NetCDF collections that publish wind only as u/v
components also serve wind speed and, where the source states the component
frame and the grid allows it, direction (`ds_core::wind`). Components
relative to a projected or rotated grid (QueryData LCC, stereographic and
rotated lat/lon areas, NetCDF's MEPS Lambert grid) are turned to true north
by the grid's convergence angle at each value's own position, in every
query type, before the direction is taken. The derived parameters work like
native ones in every query and count against the same value budget.
`derive_wind = false` turns this off for a collection.

### Derived geopotential height

GRIB, Zarr and NetCDF collections that publish geopotential (GRIB 0/3/4, CF
`geopotential`, in m² s⁻²) but no geopotential height at that level also
serve the height, geopotential ÷ g₀ (9.80665 m s⁻²) in gpm, named in the
source's vocabulary: ECMWF `z` → `gh`, wgrib2 `GP` → `HGT`, MEPS
`geopotential_pl` → `geopotential_height_pl`. A single-level collection's
surface geopotential gives the surface's height. It is computed from the
geopotential sampled at each point, resolves time, run and level as the
geopotential does, carries the CF `geopotential_height` observed property,
and counts against the same value budget. Collections that ship the height
(`gh`, `HGT`) get no second one. `derive_geopotential_height = false` turns
this off for a collection.

### Derived relative humidity and dew point

GRIB, QueryData, Zarr and NetCDF collections that have a temperature and a
dew point, relative humidity or, on pressure levels, specific humidity at a
level, but not relative humidity or dew point there, also serve the missing
one (`ds_core::moisture`). Relative humidity is in % (QUDT `PERCENT`) and
over liquid water at all temperatures, as its label and `description` say
("Relative humidity over water"); dew point is in the unit the
temperature is served in (`DEG_C` or `K`). They carry the CF
`relative_humidity` and `dew_point_temperature` observed properties. Each
value is computed from the ingredients sampled at the point, with the IFS
Tetens formula over water; a path from specific humidity takes each value's
pressure from the coverage's `z`. Relative humidity is clamped to 0–100 %
and dew point to at most the temperature. Names follow the source:
ECMWF `2t`/`2d` → `2r`, pressure-level `t`/`q` → `r` and `dpt`, wgrib2
`RH`/`DPT`, FMI `Humidity`/`DewPoint`, MEPS `dew_point_temperature_2m` and
`dew_point_temperature_pl`. They resolve time, run and level as their
ingredients do, and count against the same value budget.
`derive_humidity = false` turns this off for a collection.

### Per-step amounts

A NetCDF variable named `<name>_acc` in kg m⁻² or mm, accumulated since the
run start (MEPS `precipitation_amount_acc`), also gives `<name>`, the
amount of each step (`precipitation_amount`, in mm, labelled with the step:
`Precipitation amount (1 h accumulation)`). Its value at a step is the
accumulation there less the accumulation at the run's step before, clamped
at zero; a run's first step is its own accumulation. It works like a native
parameter in every NetCDF query, trajectory and cube included, in the run
and steps the accumulation's would use, and its `observedProperty` is the
accumulation's standard name. A trajectory sample takes its own step's step
before, sampled at the sample: on an `M` path, the step before each
sample's step in the run the path reads. A query reads each lead once, the
steps before included, and the `MC_NETCDF_EDR_QUERY_MB` and
`MC_NETCDF_EDR_QUERY_READS` caps count them.
`[netcdf] derive_per_step = false` turns this off.

## Per-engine query-type matrix

✓ supported · – not supported · n/a no model runs. An engine with model
runs serves every query type of its row but `locations` and `items` under
`/instances/{instanceId}/` too.

| Engine | locations | position | area | radius | cube | trajectory | instances | items |
|---|---|---|---|---|---|---|---|---|
| CSV | ✓ | – | ✓ | ✓ | – | – | n/a | ✓ |
| GeoTIFF | – | ✓ | ✓ | ✓ | – | – | n/a | – |
| GRIB | – | ✓ | ✓ | ✓ | ✓ level views | ✓ path | ✓ | – |
| QueryData | – | ✓ | ✓ | ✓ | – | ✓ path | ✓ | – |
| Zarr | – | ✓ | ✓ | ✓ | – | ✓ path | ✓ | – |
| NetCDF | – | ✓ | ✓ | ✓ | ✓ | ✓ path | ✓ | – |
| ODIM composite | – | ✓ | ✓ | ✓ | – | – | n/a | – |
| ODIM PVOL site | ✓ | ✓ | ✓ | ✓ | – | ✓ section | n/a | – |
| PostGIS stations | ✓ | ✓ | ✓ | ✓ | – | – | n/a | ✓ |
| PostGIS events | – | – | ✓ | ✓ | – | – | n/a | – |
| BUFR | ✓ | ✓ | ✓ | ✓ | – | – | n/a | ✓ |
| Nowcast | – | – | ✓ | ✓ | – | – | ✓ | ✓ |
| Satellite | – | ✓ | ✓ | ✓ | – | – | n/a | – |
| Station grid | – | ✓ | ✓ | ✓ | ✓ no `z` | – | n/a | – |
| Period | – | ✓ | ✓ | ✓ | – | – | n/a | – |

CAP and GeoJSON collections have no `EdrEngine`. Radius and location lists
need no engine code of their own; items serve the engine's own
`FeatureEngine`. PostGIS events serve their features through Features
`/items` only: those page by cursor (#503), EDR `items` by offset.

| Derived parameter | Engines |
|---|---|
| wind speed and direction | GRIB, QueryData, Zarr, NetCDF |
| geopotential height | GRIB, Zarr, NetCDF |
| relative humidity and dew point | GRIB, QueryData, Zarr, NetCDF; from specific humidity on GRIB and NetCDF pressure levels |
| per-step amount | NetCDF |

| Engine | Area and engine notes |
|---|---|
| CSV | stations inside the polygon with a row in the window; more than 500 stations is a 400 |
| GeoTIFF | grid at native resolution: a geographic source's own pixels, a projected source's as a regular CRS84 grid over the bbox where the raster covers it, each cell the value of the pixel holding its centre, never interpolated; the raw value `[geotiff] undetect` names, a radar's no echo, is null, as ODIM's `undetect` is, and without that key it is the number it scales to; the pixel window read is at most 1 M pixels per timestep. An EDR area across the antimeridian (`west > east`) answers one grid through it, the side a regional raster holds or both sides of a global one, each column once, and an EDR position near ±180° reads its own pixel, on a raster stored from 0° to 360° or a Lambert cone centred there too. A position query over an object store's frames, over a `datetime` interval or without one, reads up to 8 of them at once, one tile range each, so a window of 144 frames waits for 18 round trips rather than 144. A query holding a local file, a remote file the scan downloaded whole or a STAC asset reads one frame at a time, the STAC asset host having no request limit of its own, and so does every area query: an area frame's tiles are fetched on the tile pool the cold map renders share. A `datetime` list queries up to 4 instants at once (see `datetime`), one frame each, so 16 instants on an object store wait for 16 ÷ `n` round trips rather than 16, `n` the instants queried at once. No read starts past the deadline, and the query is then a 504; on a STAC source, a window of more than 400 items whose metadata is not loaded yet is a 400, as is a window whose on-demand listing does not finish within 1000 pages or 10 minutes, answered at once for the next 5 minutes, for that window and any holding it. A query that reaches its deadline is a 504. Its listing stops there and the next query over the same window goes on from where it stopped, while the item loads it started, and another request's load it waited for, go on and are kept for a retry. A window older than all a full `max_files` catalog keeps is a 404 without a listing; an open-ended `datetime` window is listed open at that end, as the STAC API writes it |
| GRIB | native grid nodes over the bbox, on a regional grid across the antimeridian too: a box around the world returns that grid whole, its longitudes running on past 180 (160 to 200) so the `x` axis is evenly spaced; `datetime` matches steps exactly; without `datetime`, the last step of the latest run that has every named parameter. Cube on the `<id>-pressure` and `<id>-model` views that `[grib] level_types` creates. A query that reaches its deadline while it waits for another request's read of a field is a 504, and that read goes on and is kept for a retry |
| QueryData, Zarr, ODIM composite, Satellite | grid over the bbox at the source's resolution, coarsened evenly past the value budget (see [Responses and limits](#responses-and-limits)), cells outside the polygon null. Zarr reads at most 8 variables per area query. Satellite: each product has its own time axis, an instant matches only a scan at exactly that time, RGB composites are not EDR parameters, and a query fetches at most 8 evicted scans and decodes at most 133 million pixels of image blocks (1024 GOES-R 2 km strips or 70 GK2A chunks). ODIM composite: a position or area query over a remote catalog, over a `datetime` interval or without one, reads up to 8 composites at once, a local catalog one at a time, and a `datetime` list queries up to 4 instants at once (see `datetime`), each instant a query of its own, with its own first read, in an EDR query slot of its own. Each read that fetches a composite itself, beside a query's first, holds a reservation of `[memory.caches] pvol_read` for its file and its decode, about 1.25 × the decoded grid, until its composite is cached; a composite another request is reading is waited for and reserves nothing. A read that finds no room waits for the query's first instead, never a 503, and no read starts past the deadline, which is then a 504. ODIM composite and Satellite: a query that reaches its deadline while it waits for another request's read of the same file or scan is a 504, and that read goes on and is kept for a retry; an ODIM composite file whose bytes do not decode, or that is gone since the scan, is a null timestep in an area or position answer, while a read that fails fails the query, never a null: the deadline a 504, a store that kept answering 429, 502, 503 or 504 a 503 `SourceUnavailable`, any other failure a 503 `ServerBusy` |
| NetCDF | CRS84 grid at the source's mean cell size, coarsened evenly past the value budget, over lat/lon or CF Lambert conformal conic, geostationary, polar and oblique stereographic, Lambert azimuthal equal-area and transverse Mercator grids, each on the earth figure it states, projected x/y in metres or kilometres, and curvilinear grids of 2-D latitude/longitude, each point placed by an inverse lookup over the nodes (a polar grid's extent reaches its pole, one across the antimeridian is `west > east`); pressure levels through `z`. Trajectory and cube sample each point like position; an M path reads the run that covers its earliest time; a cube has a `t` axis and, on pressure levels, a `z` axis, and its native cells are the area's, never coarsened. Before any read, a query is held to `MC_NETCDF_EDR_QUERY_MB` (default 544 MiB) of what its reads decode, a whole field its size and a window its cells, and to `MC_NETCDF_EDR_QUERY_READS` (default 200) reads, counting only the fields it reads: a trajectory's planned (step, level) fields, a cube's steps × the levels its positions take. Through OPeNDAP a query reads only the window of each field its points or cells sample, or the whole field when the window passes half of it, the levels it asks of a variable at one step in one request over the stored levels between them, while that reads at most half of what they hold whole (a Z path's levels, sampled at different cells, often read one by one), and the windows of a step's variables in one request of up to 16 planes (variables × levels), which the read cap counts once; the values are the whole field's. A 13-level position series over a 67-lead MEPS run is 67 requests and fits both caps, as does a six-variable surface meteogram (67 requests, not 402); read whole, the 13-level series is 871 fields and past the bytes |
| ODIM PVOL site | a station's semantics: `area` and `radius` answer only when the antenna lies inside the polygon or circle, sampled at the antenna, else a 404, as a station collection answers its stations; position samples each volume at the point, polar sampling within the radar's range; `/locations` lists the site; trajectory is a vertical cross-section. A query over several volumes reads up to four at once, each the byte ranges of the moments it samples, or the whole file when those are most of it. What a query reads and the moments it decodes are admitted by `[memory.caches] pvol_read` (default 1024 MiB); a volume that does not fit is a 503 `ServerBusy`. A read the deadline cuts off goes on in the background and caches the moments it was for, so a retry does not read them again. A volume the store refuses (401/403) is a 503 and is not read again for a minute |
| PostGIS stations | stations inside the polygon, one series each; a polygon holding more than 100 000 stations is a 400, read no further than one station past it; `/locations` holds at most `max_locations` stations (default 200 000); a list derived from the observations counts reports up to now, never rows dated in the future; a value outside its parameter's `valid_range` or equal to one of its `missing_values` is a null, its time kept; position is the nearest station within 25 km, of equally near ones the first id in byte order; see [engine-postgis](../engine-postgis/README.md) |
| PostGIS events | events inside the polygon as `Point` coverages, newest first, with the same `valid_range` and `missing_values` nulls; at most 100 000 events an answer, and a window holding more is a 400 read no further than one event past it |
| BUFR | stations inside the polygon over the in-memory retention window; a polygon holding more than 100 000 stations is a 400; position is the nearest station within `position_radius_km` (default 25 km) |
| Nowcast | the motion field (`motion_u`, `motion_v` in m/s, `motion_quality`) over the polygon's bbox; generations are instances, each valid at its anchor alone: a `datetime` holding no anchor, on an instance route or not, is a 404, so a `datetime` list answers the instants that hold one; items are tracked cells, at most 1024 per generation as in the Features API |
| Station grid | the analysis grid the map draws (each station's latest valid value within `[station_grid] max_age`, interpolated onto a CRS84 grid), read at the cell under each point; without `datetime` the latest analysis; an instant must be an analysis time; at most 96 analyses (times × parameters) per query; an analysis not ready at the deadline is a 503: one already computing goes on for a retry, and one still queued 2 s after the deadline is dropped unstarted. With a terrain, lapse-rate corrected values; with a land/sea mask, null outside it; no analysis time (404) until both are sampled |

| Period | the window grids the map draws (rolling statistics over a gridded observation collection's frames, such as radar rain accumulation in mm; see [engine-period](../engine-period/README.md)), read at the cell under each point; area at the working grid's resolution, coarsened evenly past the value budget; each window serves its end, the source's latest frame, alone: without `datetime` that end, and a `datetime` that does not contain it is a 404; a window below `min_coverage` serves nothing, and `coverage_<window>` serves the share its frames cover |
Each engine crate documents its own query details.

## HTML

- Metadata pages use the shared
  [HTML API workbench](../api-common/README.md#html-api-workbench).
- Every data query answers `f=html`, or a browser's `Accept`, with a page of
  its response: a summary, the PNG plot where the query offers one, every
  value in tables, the request as an editable form, and the full metadata
  folded below. Nothing is truncated; the value caps bound the page. The
  page of an answer too large for the response budget is a 400 naming the
  CoverageJSON alternative, `f=CoverageJSON`, and a 503 to retry while the
  budget is busy with other bodies.
- An HTML request to position, area, radius, trajectory or cube without
  coordinates (`coords`, or a cube's `bbox`) gets the query's form,
  prefilled with an example inside the collection's extent, instead of a
  400. JSON clients still get the 400.
- The `/locations` page shows 100 locations at a time with a map; `items`
  pages show a feature table.
- A collection page's request guide, here and on the shared root's page,
  gives ready EDR requests built from the queries the collection offers:
  its locations and the whole extent for stations, the values at the
  extent's centre and a small area for a grid, the whole extent for one
  answering areas alone (a nowcast, lightning events). The shared root reads
  the queries from the EDR registry, once per load.

## Configuration

This crate has no config section of its own. A collection is served when its
`apis` contains `"edr"` (the default when `apis` is omitted) and its engine
type supports EDR: `csv`, `geotiff`, `grib`, `querydata`, `zarr`, `netcdf`,
`odim`, `odim-volume`, `postgis`, `bufr`, `nowcast`, `satellite`,
`station-grid` or `period`. The runnable `collections.d/weather.toml` is a CSV station
collection (`engine_type` defaults to `csv`; `id`, `title` and
`description` are required):

```toml
id = "weather"
title = "Finnish Weather Observations"
description = "Hourly weather observations from Finnish weather stations"
data_path = "testdata/weather.csv"
apis = ["edr", "features"]
```

`collections.d/weather-analysis.toml` grids that collection's temperature
and wind speed as a station grid.

Settings: `[memory.caches] edr_response` (default 512; the deprecated
`[memory.caches] edr_response` still sizes it) and the environment variable
`MC_EDR_LOCATIONS_MAX_BYTES` (bytes, default 16 MiB); see
[Responses and limits](#responses-and-limits).

## Limits

- Data queries are served in CRS84 only.
- No `corridor` query, no `MULTILINESTRING` trajectory, no
  `resolution-x`/`-y` on area.
- No `locations` or `items` under `/instances/{instanceId}/`: no engine with
  model runs has named locations, and items are the collection's features.
- GeoJSON and CSV only on station collections; no GeoJSON for area; no
  NetCDF output.
- Along-path trajectory only on GRIB, QueryData, Zarr and NetCDF; cube only
  on GRIB level views, NetCDF and station grids.
- An `area` or `radius` with a `datetime` list answers stations at identical
  coordinates with one coverage per station and instant, not one series per
  station.
- `parameter_names` entries carry no `dataType`, and every CoverageJSON
  range is encoded as `float`.
- `position`, `area`, `radius`, `trajectory` and `/locations/{locId}` ignore
  query parameters they do not define. `cube`, `items`, `/locations` and
  `/instances` reject them with a 400.

## Testing

```bash
cargo test -p api-edr
```

The tests drive the router with mock engines. They validate the
CoverageJSON they produce against `schemas/coveragejson.json`, metadata and
`/locations` against both vendored EDR OpenAPI bundles, 1.1 and 1.2
(`tests/support/edr_schema.rs`; see [schemas](../../schemas/README.md)), and
`/api` against the OpenAPI 3.0 meta-schema, checking that every status a
route answers is documented. End-to-end tests with real engines and
fixtures are in `crates/server/tests/` (`edr_geojson.rs`,
`edr_locations_filter.rs`, `empty_catalog_edr.rs`, `grib_cube_edr.rs`,
`netcdf_edr.rs`, `satellite_edr.rs`).

Contributor rules are in [CLAUDE.md](CLAUDE.md).
