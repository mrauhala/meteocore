# engine-postgis

Serves observations stored in PostgreSQL/PostGIS through MeteoCore's EDR,
Features, Tiles, WMS and Maps APIs.

## What it solves

Weather stations and lightning detectors often write straight into a
database. This engine publishes those tables as OGC collections without an
export pipeline, an ingest step or a MeteoCore-specific schema: TOML maps
existing tables and columns to collections and parameters, and the engine
reads them in place.

## How it works

- A background loop refreshes a metadata snapshot (locations, extents,
  station properties) every `metadata_refresh_secs`. Location lists,
  station features and extents come from it; values and events are read
  per request.
- Identifiers are validated at load and quoted; values are bind parameters.
- Before serving data, each refresh checks the mapped time and geometry
  columns in the database. Advisory privilege and index findings go to the
  log.
- Collections on the same `(host, port, database, user, sslmode,
  sslrootcert)` share one connection pool.

| `observations.shape` | Layout | EDR | Features | Tiles | WMS, Maps |
|---|---|---|---|---|---|
| `long` | Row per value: station, time, parameter, value | `locations`, `position`, `area`, `radius` | Station inventory | Vector (MVT); raster with the map layers | [Station layer](#station-map-layers) per parameter |
| `wide` | Row per station and time, column per parameter | same | same | same | same |
| `per_parameter` | Table per parameter: station, time, value | same | same | same | same |
| `events` | Point events with own time and geometry (lightning) | `area`, `radius` | One feature per event, paged by cursor | Raster | Age layer `lightning_age`, unit `min` |

## Configuration

### Database role and indexes

Use a dedicated read-only login. The engine sets no session limits itself:

```sql
CREATE ROLE meteocore_ro LOGIN PASSWORD '<password>' NOINHERIT;
GRANT CONNECT ON DATABASE weather TO meteocore_ro;
GRANT USAGE ON SCHEMA public TO meteocore_ro;
GRANT SELECT ON public.stations, public.observations TO meteocore_ro;
ALTER ROLE meteocore_ro SET default_transaction_read_only = on;
ALTER ROLE meteocore_ro SET statement_timeout = '5s';
ALTER ROLE meteocore_ro SET lock_timeout = '2s';

CREATE INDEX ON public.stations USING GIST (geom);
CREATE INDEX ON public.stations USING GIST ((geom::geography));
CREATE INDEX ON public.observations (station_id, time DESC);
```

Index every observation table on `(station, time)`, and an event table on
time and (GiST) geometry. The two registry indexes serve the registry-only
area (`geom`) and nearest-station (`geom::geography`) queries. A catalog
check logs a warning for each missing index. Every statement orders by
the table's own columns, so on a `timestamp without time zone` column the
time index serves the order too.

A statement the `statement_timeout` cancels is logged at WARN and answered
503 with `Retry-After: 1` (EDR: 504), as a read past its time budget is in
every engine. A statement still running at the request deadline of an EDR
query, a Features page of events or a GetFeatureInfo pick gets the same
answer at that deadline: the engine logs its SQL template at WARN, asks the
server to cancel it and closes its connection rather than return it to the
pool. The map layers' strike-window and station-frame reads, cache fills
other map requests join, are bounded the same way by the deadline of the
map request that started them: they wait for a connection only until it,
and a read already running gets 3 seconds past it, so a frame that takes a
little longer than the deadline still serves the retry, before it is
canceled too. Area queries and these reads together use at most the pool
size minus two connections (at most 16), so map requests leave connections
free for the other queries on the same database. No request waits for a
free pooled connection longer than 30 seconds; past that it is answered
503 with `Retry-After: 1`. Connecting to a host that does not answer fails
after 5 seconds, or the DSN's own `connect_timeout=<seconds>`, and a server
that accepts the connection has 5 more to complete the login. The role's
`statement_timeout` stays the backstop, for a cancel that cannot reach the
server and for the reads no request deadline ends: the metadata refresh and
a station grid's analysis reads.
Until a metadata refresh has checked the tables, queries answer 503 with
`Retry-After: 1` too. Any other database error is a 500 whose body names
nothing internal.

Put the DSN in an environment variable
(`export OBS_DSN='postgres://meteocore_ro:…@127.0.0.1:5432/weather'`); a
literal URL in `dsn_env` is rejected unless `MC_ALLOW_INLINE_DB_URL=1`.

### TLS

The DSN's `sslmode` and `sslrootcert` mean what they mean to `psql`. For a
database reached over a network, use
`…/weather?sslmode=verify-full&sslrootcert=/etc/meteocore/db-ca.pem`.

| `sslmode` | Encrypted | Server verified |
|---|---|---|
| `disable` | never | no |
| `prefer` (default) | if the server offers TLS and the handshake succeeds | no |
| `require` | always | no; with `sslrootcert`, as `verify-ca` |
| `verify-ca` | always | its certificate is signed by a CA in `sslrootcert`, which is required |
| `verify-full` | always | that, and the certificate names the DSN's host; without `sslrootcert`, or with `sslrootcert=system`, the CAs are the system's |

- `sslrootcert` is a PEM file of one or more CA certificates, read when the
  pool is built: restart to apply a replaced file.
- `verify-full` reads the certificate's subject alternative names, never its
  common name; a host given as an address needs an address entry. The server
  certificate must be X.509 version 3 and signed by the CA, not the CA
  certificate itself.
- A combination that would verify less than it says fails the collection at
  load with the reason: `verify-ca` without `sslrootcert`, or `sslrootcert`
  with `disable` or `prefer`. So do `sslmode=allow` and client certificates
  (`sslcert`, `sslkey`), which are not supported.
- PostgreSQL has no TLS on a Unix socket, so `require` and stronger fail
  there; leave `sslmode` out.
- A database on another host that is not verified logs a warning at load.
- A failed handshake counts as an unreachable database: the log has the
  cause, such as `UnknownIssuer` or `NotValidForName`.

### Station collection

A file under `collections_dir` (inline: `[[collections]]` and
`[collections.postgis…]`). No shipped example under `collections.d/` uses
this engine.

```toml
id = "surface-obs"
title = "Surface observations"       # required, like description
description = "Hourly station observations"
engine_type = "postgis"
apis = ["edr", "features", "tiles"]

[postgis]
dsn_env = "OBS_DSN"

[postgis.stations]           # optional if observations.geom_col is set
table = "public.stations"    # schema.table, or a bare name in public
id_col = "station_id"
label_col = "name"
geom_col = "geom"
property_cols = ["country"]  # Features properties and filters
# where = "active = true"    # fixed filter, see below

[postgis.observations]
shape = "long"
table = "public.observations"
station_fk_col = "station_id"
time_col = "time"
param_col = "parameter"
value_col = "value"

[[postgis.parameters]]       # at least one
name = "t2m"                 # what clients request
source_key = "temperature"   # value in param_col; default: name
label = "2 m air temperature"
unit = "degC"                # a label; no conversion
observed_property = "air_temperature"   # default: name
valid_range = [-80.0, 60.0]  # optional, inclusive [min, max]
missing_values = [-32766]    # optional, at most 16 codes
```

| `[postgis.observations]` field | Shapes | Meaning |
|---|---|---|
| `table` | `long`, `wide`, `events` | Required; `per_parameter` lists its tables under `tables` |
| `station_fk_col`, `time_col` | station shapes | Required; for `per_parameter`, defaults each table may override |
| `param_col` | `long` | Column holding the parameter's `source_key` |
| `value_col` | `long`, `per_parameter` | Value column (a default for `per_parameter` tables) |
| `columns` | `wide` | `[{ parameter = "<source_key>", column = "<col>" }]` |
| `tables` | `per_parameter` | `[{ parameter, table }]`; each may override `station_fk_col`, `time_col`, `time_col_tz`, `value_col`, `geom_col` |
| `time_col_tz` | all | Zone of a `timestamp without time zone` column, e.g. `"UTC"` |
| `geom_col` | all | Observation point geometry; required for `events` |
| `locations_window` | station shapes | Window for observation-derived locations: an ISO 8601 duration (default `"PT24H"`) or `"all"` |
| `id_col`, `extent_bbox` | `events` | Required: with the time, the event's key (unique, never NULL); advertised `[west, south, east, north]` |
| `default_datetime` | `events` | EDR and Features window without `datetime`, and the map window; default `"PT1H"` |

Locations come from the registry, from `observations.geom_col`, or both. A
registry alone advertises every station, with or without data. Observation
geometry advertises the stations reporting within `locations_window`, up to
now (a station whose only rows are dated in the future is not listed), with
the ID as label; with a registry too, registered reporters take its label,
properties and geometry, and `where` filters only that metadata. For
`per_parameter`, observation geometry counts only when every table has one.

`where` is a fixed filter on the registry of at most 512 bytes:
`column OP literal` (`=`, `<>`, `!=`, `<`, `<=`, `>`, `>=`),
`column IN (literal, …)` and `column IS [NOT] NULL`, joined by `AND`, `OR`
and parentheses. A literal is a number, a `'string'`, `TRUE` or `FALSE`; a
column may be qualified (`stations.active`) or double-quoted. Config load
refuses anything else, `NOT`, `LIKE`, `BETWEEN`, casts, function calls and
subqueries included: put such a filter in a view and name it as `table`.

### Missing values and valid ranges

Some sources store a code such as `-32766` instead of NULL. A value outside
a parameter's `valid_range`, or equal to one of its `missing_values`, reads
as NULL. Config load requires finite numbers, `min <= max` and at most 16
codes.

- EDR series keep the row's time with a null value; an event keeps its
  place with a null value.
- The station map layers and a
  [`station-grid`](../engine-station-grid/README.md) collection over this
  one use each station's latest valid value.
- The location list, the temporal extent and the value budget still count
  the row. Features properties come from the stations table and are not
  filtered, nor are the event attributes a nowcast reads.

The test runs in SQL on the value cast to `double precision`. A `real`
column's `-999.9` is therefore not the TOML `-999.9`: list the code as it
reads back in `double precision`, or exclude it with `valid_range`. NaN
falls outside every range.

### Column requirements

- Geometry is a Point with SRID 4326 (X = longitude); prefer
  `geometry(Point, 4326)`.
- `timestamptz` columns must not set `time_col_tz`; `timestamp without time
  zone` columns must. PostgreSQL validates the zone name.
- Values are cast to `double precision`; NULL stays missing.
- Registry rows need a non-NULL id, a non-NULL text label and a non-empty
  geometry; filter others out with `where` or a view.
- Station properties may be boolean, integer, real, double precision or text.
- Identifiers match `^[A-Za-z_][A-Za-z0-9_]{0,62}$`. Use a view for joins,
  casts or reprojection.

Each refresh first checks the time and geometry columns in the catalog
(five-second deadline). A geometry column not declared `Point, 4326` is
sampled (128 rows per source), and every geometry a query returns is checked
before use. A mismatch blocks data queries and degrades `/health` until a
refresh succeeds. A registry row or property column that breaks the rules
above fails the refresh, which keeps the previous snapshot.

### Station map layers

A station collection that lists `wms` or `maps` in `apis`, or has a
`[postgis.map]` section, draws each parameter as a map layer: every cached
station is a disc coloured by its latest value. In WMS, a collection of
several parameters has a layer `<collection>/<parameter>` each, such as
`surface-obs/t2m`, and `<collection>` draws the first; a single parameter
is the layer `<collection>`. Maps and Tiles select one with
`parameter-name`, by default the first. Listed with `tiles`, the layers are
raster tiles beside the station vector tiles. A collection that lists only
`tiles` and has no `[postgis.map]` serves vector tiles alone.

```toml
[postgis.map]            # optional; the defaults are shown
max_age = "PT1H"         # ISO 8601, at most P7D
time_step = "PT10M"      # whole seconds, PT1M to PT6H
marker_size = 6          # disc diameter in pixels, 1 to 64
draw_missing = false

[wms]                    # styled like any raster layer
colormap = "temperature"

[[wms.parameters]]
name = "t2m"
min = -30.0
max = 30.0
```

`[postgis.map]` needs `wms`, `maps` or `tiles` in `apis` and is rejected
on the events shape. An unknown key in it is a load error.

- A frame at `TIME` shows each station's latest valid value in
  `[TIME - max_age, TIME]`. A station without one is left out, or with
  `draw_missing = true` drawn in the palette's `nodata_color` (transparent
  unless the palette sets one).
- The layers advertise `time_step` steps over the newest six hours of data,
  updated on refresh; without `TIME` they draw the newest step. A `TIME`
  floors to its step, counted from 1970-01-01T00:00Z.
- Where discs overlap, the value farthest from the middle of the layer's
  default style range (its `min` and `max`, else the palette's end stops)
  is on top. Stations without a value lie under the rest.
- Rows can arrive late or be corrected. With the layers on, each metadata
  refresh fingerprints the station list and the rows the advertised frames
  read, and a change redraws the collection's cached frames. Responses to
  an explicit `TIME` therefore revalidate rather than being `immutable`.
  A late row older than the advertised frames' windows is not detected.
- A frame is one set-based read over every cached station, cached
  (`[memory.caches] station_frame`, default 32) so the tiles of one map share
  it. A frame that would read over 2 000 000 rows (every station's rows
  within `max_age`) fails with an error that names `max_age`.
- WMS GetFeatureInfo does not answer these layers (`queryable="0"`): a
  marker's latest value within `max_age` is not what an EDR position query
  returns.

CSV and BUFR station collections serve the same layers from their
in-memory rows, configured by `[csv.map]` or `[bufr.map]` with the same keys
and defaults, and drawn by the same shared code, so a station looks the
same in all three.

### Event collection

Top-level fields and `[postgis]` as above, with any of `edr`, `features`,
`wms`, `maps` and `tiles` in `apis` and no `[postgis.stations]`:

```toml
apis = ["edr", "features", "wms", "maps", "tiles"]

[postgis.observations]
shape = "events"
table = "public.lightning"
id_col = "id"
time_col = "time"
time_col_tz = "UTC"          # a timestamp without time zone column
geom_col = "geom"
extent_bbox = [4.0, 54.0, 42.0, 72.0]

[[postgis.parameters]]
name = "peak_current"        # source_key is the column name
label = "Peak current"
unit = "kA"
```

Without a `[wms]` palette the layer takes the built-in `lightning_age`
style, 0–60 minutes, which fits the default one-hour window; for another
window, set `[wms] max` to its length in minutes. A map frame draws the
events of the `default_datetime` window ending at `TIME` (floored to the
minute) as discs of 2-pixel radius, valued by age in minutes. Advertised
times are one-minute steps over the newest six hours of data; without `TIME`
the frame follows the newest step, updated on refresh. Each window is one
read, cached (`[memory.caches] lightning_strike`, default 32) and capped at the
newest 200 000 events.

Events can land late and out of order: the table's writer inserts what its
source publishes, when it publishes it. So a frame is settled only once its
window ends an hour or more before the newest event the last refresh read
(the hour EDR and Features responses use for late observations). Until
then, an explicit `TIME`, a future one included, revalidates
(`max-age=60, must-revalidate`) rather than being `immutable`, and the
frame is read again after each refresh that finds a newer event: one window
read per refresh for each such frame a client asks for again, at most 60
frames at the one-minute step plus any past the newest event. The frame's
earlier window and renders stay in their caches until evicted. An event
written late while no newer one arrives is drawn once one does, or once
the frame settles. A settling frame is read once more, its responses are
`immutable`, and later refreshes keep its read. With no events yet no
frame settles, and while ingest is stalled none within that hour of the
newest event, or after it, does.

WMS GetFeatureInfo answers the events of the frame's window whose drawn
disc covers the clicked pixel, newest first, with their time, id, the
configured parameters, `type`, `peak_current_ka` and `feature_id`, the
event's Features id (`<id>@<time>`, below): one statement per request, on
the EDR bridge, with every such event counted.

A nowcast `lightning_source` reads the same table. Optional
`cloud_indicator_col` (0 cloud-to-ground, 1 intra-cloud), `peak_current_col`
(signed kA) and `coverage_bbox` (where detection is guaranteed) feed it.

With `features` in `apis`, Features `/items` serves one feature per event
(#503): its point (null for a NULL or empty geometry) and the properties
GetFeatureInfo answers, but for `feature_id`. Its id is the event's key,
`<id>@<time>`, such as `4711@2026-06-08T12:00:00.123456Z`, the pick's
`feature_id`, and `/items/{featureId}` reads it back
with one lookup on the `(time, id)` primary key. An id is written one way
only: an id that is not of that form, the same key written another way
(`017@…`, a `+02:00` time), an id holding a NUL, or one the column cannot
hold (`abc` for a `bigint`) is a 404 without a query, and as a cursor a
400. Integer and text id columns are compared in their
own type; another type (`uuid`) is compared as text, after the time
column's index probe.

- `bbox` (edges included, across the antimeridian too) and `datetime`
  select in SQL; without `datetime`, the `default_datetime` window ending
  now, which the `next` link then names explicitly, so every page of a
  chain reads that one interval. No `sortby` and no property filters.
- Newest first, ties on one time by id as text. A page is one statement
  that starts after the cursor in its `next` link, the last event's key,
  through the `(time, id)` index: no offset scan. `offset` is a 400.
- No statement counts. `numberMatched` is reported only on a first page
  that holds every match, and left out of every other page.
- The reads run on the shared query runtime, never a request worker, and
  end at the Features 30 s deadline, canceled in the database; the role's
  `statement_timeout` is the backstop.
- `numberItems` is left out of the collection: the table is not counted.
  The temporal extent is the snapshot's.
- `tiles` stays the strike layer's raster tiles; there are no vector tiles
  of events.
- Index the table on `(time, id)`, a TimescaleDB hypertable's key, and its
  geometry with GiST. The key must be unique and the id never NULL.

## Queries and budgets

- `position` picks the nearest station within 25 km. Of equally near ones,
  such as one site under two ids, the first id in byte order answers, always
  the same one. The station is picked before its data is read: without data
  in the window it is a 404, even if the station beside it has some. An
  `area` or `radius` returns every station. An instant `datetime` matches
  that timestamp exactly.
- `radius` runs as an area query over a circle polygon.
- An area polygon is read as every engine reads it before any statement
  runs, so what that refuses is a 400 (`POLYGON Z`, `M` and `EMPTY`
  included), and PostGIS gets it written out again as a bind. A
  `west,south,east,north` box across the antimeridian covers both sides.
- Without `datetime`, station queries read full history and event queries
  the `default_datetime` window ending now. Events come newest first.
- No data in the window: 404 for `locations`/`position`; the station is left
  out of `area`/`radius`. An empty area is an empty collection.
- Registry-only areas use `ST_Within` (boundary excluded); observation-derived
  ones test the cached locations (boundary included).
- Station Features: `bbox`, paging and property filters; `datetime`/`sortby`
  are 400. With `edr` in `apis`, each station links (`rel="related"`) to its
  EDR location. Event Features: see [Event collection](#event-collection).

A response holds at most 500 000 values (NULLs and filtered values
included), and an area at most 100 000 coverages: 100 000 stations, each
station inside the polygon counted, data in the window or not, before any
observation is read, or 100 000 events. Windows up to 12 hours run
one statement per observation table. Longer windows and no `datetime` run
one per station (and parameter, for `per_parameter`), each at most 10 000
rows; past 20 000 statements a window runs per table again and no
`datetime` is refused. Each breach is a 400 saying what to narrow.
Formats: [api-edr](../api-edr/README.md),
[api-features](../api-features/README.md).

## Operations

| `[postgis]` field | Default |
|---|---|
| `metadata_refresh_secs` | 300 |
| `pool_size` | 2 × CPUs, clamped to 4–16; at most 32 |
| `pool_label` | the `pool_key` label of the pool metrics: a 12-digit hash of the connection's host, port, database, user and TLS settings, the same after every restart. See below |
| `max_locations` | 200 000; 1–1 000 000, not for `events` |

- A location list over `max_locations` is cut and served, `/health` reports
  degraded and `postgis_locations_truncated` is 1. A station costs under
  1 KiB of cache.
- `/health` also follows a `SELECT 1` ping every 30 s on its own connection
  and the schema check. A failed refresh keeps the previous snapshot; a
  database down at boot gives a degraded collection that recovers once the
  database answers.
- The temporal extent, of the collection and each location, ends at the
  latest observation not after the refresh (for `per_parameter`, in the
  first table); rows over 10 minutes ahead log a warning. A `timestamp
  without time zone` column in a daylight-saving zone can end it up to an
  hour late during the repeated autumn hour; `timestamptz` or UTC avoids
  that.
- Reload keeps unchanged collections' engines. Pools are shared: the first
  pool's size wins, and a second password for the same pool fails that
  collection.
- Whoever can read `/metrics` sees the `pool_key` label, so by default it
  names no user, host or database. An INFO log line, "connection pool
  created", gives each label's host, port and database when the pool is
  built. The hash is an identifier, not encryption: someone who guesses the
  whole connection can confirm it. Set `pool_label` for a readable name; it
  is served as written.
- `/metrics`: `postgis_up`, `postgis_locations_truncated`, `postgis_pool_*`,
  refresh and ping counters, `lightning_strike_cache_*` (event maps) and
  `station_frame_cache_*` (station map layers).

## Limits

- TLS without client certificates or revocation lists (see [TLS](#tls)).
- No interpolation between stations (a
  [`station-grid`](../engine-station-grid/README.md) collection over this
  one grids them), no trajectory, cube or corridor, no vertical axis, no
  forecast instances.
- No DDL: the engine creates no tables or indexes. TimescaleDB hypertables
  are read as ordinary tables.

## Testing

```bash
cargo test -p engine-postgis    # unit tests, no database
MC_TEST_POSTGIS_DSN=postgres://… cargo test -p engine-postgis --test db -- --nocapture --test-threads=1
```

The database tests skip without `MC_TEST_POSTGIS_DSN` (they fail instead
with `MC_TEST_POSTGIS_REQUIRED=1`, as in CI, which runs them on
PostgreSQL 17 with PostGIS and TimescaleDB). The TLS test also needs
`MC_TEST_POSTGIS_CA`, the CA of the database's `localhost` certificate. They need a superuser to create
the extensions and their own schemas of synthetic stations. Contributor rules
are in [CLAUDE.md](CLAUDE.md).
