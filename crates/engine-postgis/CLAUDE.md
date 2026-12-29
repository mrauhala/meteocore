# engine-postgis crate — Claude Instructions

PostGIS/TimescaleDB observation engine (`EdrEngine` + `FeatureEngine` +
`MapEngine`: the events shape's strike layer, #504, and the station shapes'
symbol layers, #1063, drawn through the shared helper:
`ds_render::station_symbols` + `ds_core::station_map`, #1204).
Read the root `CLAUDE.md` first — Critical Rule 8 (SQL safety) is enforced
in CI by `scripts/check_sql_safety.sh`: keep `SELECT` keywords in plain
`String` literals, never inside `format!`; no string concatenation onto SQL
literals; no `push_str(variable)`.

## Prerequisites & schema shapes

- PostgreSQL ≥ 13 + PostGIS ≥ 3.0. TimescaleDB is a supported *deployment*
  choice (hypertables plan well), but the engine never branches on it.
- Three schema shapes via `observations.shape`: `long` (EAV), `wide`
  (column-per-parameter), `per_parameter` (table-per-parameter; one fan-out
  query per param).

## Location modes (#433/#439 — derived, not flagged)

The `[postgis.stations]` table is optional; locations can be derived from
the observations table's own geometry (`observations.geom_col`;
per_parameter inherits or overrides per table):

- stations present, no obs geom → **stations-only** (original behavior):
  the whole registry is advertised, data or not. Live
  `ST_DWithin`/`ST_Within` SQL for position/area.
- stations present + obs geom → **orphan fallback (mode B)**: membership =
  the windowed observation reporters; the stations table supplies only
  metadata (label/properties/authoritative geometry) for the registered
  subset. Reporters without a stations row are bare orphans (`label = id`).
  **A registered-but-silent station is NOT advertised** — use stations-only
  mode to advertise the full registry.
- no stations + obs geom → **observations-only (mode A)**: every location
  derived from the obs table (windowed reporters, bare).
- no stations + no obs geom → hard config error.

Derivation rules (hard-won from production timeouts):

- Orphan/derived locations use `SELECT DISTINCT ON (station_fk)`; for
  `per_parameter`, **one query per table, NOT a single `UNION`** — a UNION
  of N multi-second scans runs as one statement and blows a read-only
  role's `statement_timeout` (#435). Deduped by id in Rust
  (`DerivedLocations`); each query fetches `max_locations + 1` rows and the
  merged list stops at `max_locations` (below).
- The derivation is **time-windowed by default**
  (`observations.locations_window`, ISO 8601 duration, default 24 h;
  `"all"` = full history) — restricts the scan to recent hypertable chunks
  (~0.1 s vs >5 s full-history, #438) and advertises only
  currently-reporting stations. A climate-style collection sets
  `locations_window = "all"` and needs a role `statement_timeout` big
  enough (or a pre-materialized locations table).
- Both windows end at the refresh's `now` (#1139), as the temporal extent
  does: without that bound, a station known only by rows dated in the future
  was listed, and every request for it inside the advertised extent was a
  404. Two ids are two locations: the engine never links them, by position
  or otherwise. That belongs in the ingest or a view. The derivation is
  prepared anew each refresh, not cached: a generic plan takes the range
  between two unknown time bounds for 0.5 % of the table and may pick a plan
  for that.
- In modes A/B, position = nearest-by-haversine and area = exact
  point-in-polygon (#671), both **in-memory** from the cached location set.
  The per-request observation fetch (`WHERE station_fk = $1`, or
  `= ANY($1)` on the set-based area path, #1062) is identical in every
  mode.
- **The nearest station is a total order: distance, then id in byte
  order**, in `build_position` (`id_byte_order`, `::text COLLATE "C"`) and
  `nearest_in_memory` (`str` comparison) alike; engine-bufr answers the
  same from its id-sorted snapshot. Keep both in step: distance alone let
  the database, or the list order, choose between co-located stations.
  The station is chosen before its data is read, as in engine-bufr: a pick
  by data would let a `datetime` list, one query per instant, switch
  stations inside one series.
- Scaling for very large tables: pre-materialize a distinct `(id, geom)`
  view and wire it as the `stations` block, and/or raise
  `metadata_refresh_secs`.

## Security & connection rules

- **DSN via env var only:** `[postgis].dsn_env` names an env var; a literal
  `postgres://` URL in TOML is rejected unless `MC_ALLOW_INLINE_DB_URL=1`.
- **TLS follows the DSN's `sslmode` as libpq means it (#531, `tls.rs`):**
  the driver knows only `disable`/`prefer`/`require`, so
  `tls::take_ssl_params` takes `sslmode` and `sslrootcert` out of the DSN
  before it parses the rest; `pool::normalize_dsn` is the one DSN parser.
  A setting that asks for more than it would get (`verify-ca` without
  `sslrootcert`, a root under `prefer`, client certificates, `allow`) is a
  load error, never a weaker mode; its message names no DSN value, since
  `/health` shows it.
  - Every connection goes through the pool's `tls::Connector`: the pool's
    own, `DbPool::connect_apart` (ping, schema validation) and
    `Connector::cancel`. Never call `tokio_postgres::connect` or
    `cancel_query` elsewhere in the engine: a connection opened another way
    disagrees with the pool about the server.
  - Only `prefer` retries without TLS, and only after a `HandshakeError`
    (one WARN per pool). The driver itself does not retry, which would make
    an upgrade cut off a server with a broken TLS setup.
  - `WithoutHostName` still checks that the server holds its certificate's
    key: SCRAM channel binding relies on it.
  - A pool whose mode leaves the server unverified WARNs once at build for a
    host that is not local (`pool::exposure`).
  - The driver's `Display` of a TLS error leaves out the cause: log `?e`.
  - `src/tls/tests.rs` runs real handshakes against a server of its own;
    `tests/support/tls.rs` against PostgreSQL in CI, where the workflow turns
    TLS on, so every database test runs over it.
- Every identifier: `ds_core::config::is_valid_sql_identifier` at load +
  `security::quote_ident` at emit. Every value: `$N` bind.
- **An area polygon is parsed before any SQL (#1494).** Every mode reads
  `coords` with `ds_core::feature::parse_area_coords`, so a polygon it
  refuses is its 400, with its length and vertex caps; the events and
  stations-only statements bind `polygon_wkt` of the parsed polygon, never
  the client's text. PostGIS would refuse what the parser takes (an open
  ring, three pairs, `-0` against `0`) with an error the API hides as a
  500, so `ring_wkt` closes each ring bytewise and pads it to four points.
  The bbox form across the antimeridian is written as its two halves, a
  `MULTIPOLYGON`, as `footprint_wkt` writes a pick across it. Never map
  PostGIS's `XX000` to a 400: it also covers real server faults.
- **`stations.where` (`where_clause`) is config-time only and accepted by a
  grammar, not a blocklist (#1617):** `ds_core::config`'s `where_clause.rs`
  parses `column OP literal`, `IN (literal, …)`, `IS [NOT] NULL`, `AND`/`OR`
  and parentheses, and config load refuses the rest, naming the place and
  pointing to a SQL VIEW. No function call (`current_user` included),
  subquery, cast or comment can be written in it. Widen it only with a
  production of its own and cases in `refuses_everything_else`.
- **Session limits come from the role, not the engine:**
  `statement_timeout`, `lock_timeout`, `default_transaction_read_only` are
  set via `ALTER ROLE meteocore_ro SET ...` (crate README). The engine uses
  `RecyclingMethod::Fast` and issues no `SET` on checkout, so **a superuser
  DSN or an unconfigured role bypasses those limits entirely** — the
  role-setup SQL is operationally mandatory, not optional. The request
  deadline (below) ends request statements earlier; the role's timeout is
  the backstop for a cancel that cannot reach the server and for the reads
  no deadline ends.
- **Request statements end at the request deadline (#1500).** Every
  `engine.rs` statement path (EDR, Features event pages, GetFeatureInfo
  picks, all on the query runtime) runs through
  `statement_deadline::Checkouts`: `Checkouts::current()` reads
  `ds_core::deadline::current()` on the calling thread, `get` checks a
  connection out, `block_on` races the call against the deadline. Past it
  the call is `DeadlineExceeded`, logged once at WARN with the stopped
  statements' SQL templates (never binds), the server is sent a cancel
  for each connection the call still holds (spawned on the calling
  runtime, `CANCEL_TIMEOUT` 2 s each), and those connections are
  discarded (`Object::take`), never recycled. Two races decide that shape:
  a token is kept from checkout until the connection is given back and only
  tokens still out are used (a pooled connection may be running another
  request's statement), and a canceled connection never returns to the
  pool (a late cancel would hit its next statement). Run a statement
  through `Conn::rows`/`row_opt`, or `Conn::run` for a stream or a
  prepared statement, so the log names it. No deadline: nothing tracked,
  no token taken, the call runs to its end as before. Never add a
  request-path statement outside `Checkouts`.
- **Map-layer cache fills end with their render.** The strike-window and
  station-frame reads (`maps::read_window`, `station_map::read_frame`) run
  through `Checkouts::for_fill` on the render's blocking thread, under its
  request deadline. Each takes one of the pool key's `fanout_limiter`
  permits (`Checkouts::permit`), then a connection, waiting for each only
  until the request deadline, so no fill starts a statement past it. A
  statement already running gets `MAP_FILL_GRACE` (3 s, one default render
  deadline) more, so a frame read just past the deadline lands in the
  cache for the 503's retry; then it is stopped, canceled and discarded as
  a request's is. The render answers at its deadline; the fill holds its
  render slot, permit and connection at most the grace longer. A frame
  slower than the deadline plus the grace is never drawn: each retry reads
  it again and is stopped again. Other renders wait for a fill until their
  own deadline (`get_or_insert_with_until`, `DeadlineExceeded`). The grace
  needs a call whose statements run one at a time on one connection (a
  wait it ends early drops no running statement): never give it to a
  fan-out. Both reads stream (`query_raw`): `maps::collect_strikes` converts
  each row to a `Strike` as it arrives and ends at the first row past
  `MAX_WINDOW_STRIKES`, so a fill holds at most 200 000 strikes of 32 B
  (#1617). Never collect a window's `Row`s. A station grid's analysis reads
  run on its compute pool, without a deadline.
- **Per-URL pool** shared across collections on the same
  `(host, port, db, user, sslmode, sslrootcert)` tuple; first-caller-wins on size;
  `HARD_POOL_CAP = 32`. A checkout waits at most `pool::POOL_WAIT_TIMEOUT`
  (30 s, the longest request deadline) for a free connection; past it the
  checkout is `ResourceExhausted` (`pool::checkout_error`), so a call
  without a deadline (the metadata refresh) never waits without bound.
  Opening a connection is bounded too (#1617): the TCP connect by the DSN's
  `connect_timeout` or `pool::CONNECT_TIMEOUT` (5 s), and the whole of it,
  login included, by deadpool's `create_timeout` (a connect timeout per DSN
  host plus 5 s); past either the checkout is the opaque 500 of an
  unreachable database.
  Across incremental reloads (#574) a reused engine keeps its pool, and `PoolRegistry::seed` pre-registers those pools into
  each load so rebuilt collections on the same DSN join them — DSN sharing
  is a standing invariant, not load-time-only.

## Advisory privilege audit

`privileges.rs` inspects the effective pool connection role and all mapped
relations once per engine build. Use PostgreSQL's privilege functions for
inherited/owner/table/column grants; never probe a write or warn on extra SELECT
columns. The read-only transaction has a two-second deadline including pool
acquisition, preserves stricter role timeouts and restores session settings.
Discard unfinished connections on timeout/error/cancellation.

A failed audit logs unchecked once and retries on refresh or a reachable ping;
it never changes metadata, readiness or public API errors. Successful audits
skip subsequent I/O. Warnings are deduplicated by role/relation/privileges within
the shared pool, including across incremental reloads, but rebuilt engines
inspect permissions afresh. The weak registry must not retain dead pools.

## Advisory index audit

`indexes.rs` follows the privilege audit lifecycle independently; both run
concurrently, each bounded to two seconds. `catalog.rs` shares their read-only
transaction, stricter-timeout preservation and connection-discard rules. Never
scan source data, run EXPLAIN, or execute suggested DDL in these audits.

Derive access paths from resolved mappings: station/time on every observation
table (including per-parameter overrides), event time/geometry, and station
geometry/geography only in stations-only mode. B-tree key prefixes accept either
sort direction and long-shape parameter equality keys; INCLUDE is not a key.
Inspect validity and spatial operator-family support. Partial/expression keys,
custom operator classes/collations and alternative methods are inconclusive,
not proof that an index is missing. Views are not traced; materialized views
are direct relations. Accept valid logical parent indexes; do not infer missing
partition/chunk indexes from a parent's storage or absent matching parent index.
Bound catalog rows too (4096 index keys per relation). Deduplicate by pool,
relation, mapped access path and finding; rebuilt engines inspect afresh.

## Database schema validation

`validation.rs` checks every resolved timestamp and used geometry mapping on
initial/periodic metadata refresh, using a dedicated connection and a five-second
collection deadline. Preserve stricter role statement timeouts. Timestamp types
and `time_col_tz` must agree; PostgreSQL validates zone names. Never require a UTC
session. Catalog typmods reject known incompatible geometry; generic views use a
128-row sample (limit before filtering) and a boolean appended LAST to every
geometry-producing query. Check that boolean before using coordinates, including
EDR, metadata, EventSource and map-cache fill paths. No request-time catalogs.

The engine's pending/valid/invalid schema state is separate from ping reachability.
Only successful validation AND metadata publication permits live DB queries;
confirmed mismatches also block cached location/feature access. Initial empty
config-seeded metadata remains available. Ping success retries pending/invalid
validation but cannot itself clear it. Transient failures preserve previously
validated snapshots. Keep server live-health mapping and database recovery tests
in step when changing this lifecycle.

## Station-list cap (`[postgis] max_locations`, #1061)

- One cap for every station shape: default
  `ds_core::config::POSTGIS_DEFAULT_MAX_LOCATIONS` (200 000), validated at
  load to `1..=POSTGIS_MAX_LOCATIONS_CEILING` (1 000 000); rejected on the
  events shape. Never a silent cut: every location query fetches
  `max_locations + 1` rows (`query::location_fetch_rows`), and one past the cap
  keeps the first `max_locations` in query order and sets
  `CollectionMeta::locations_cut` (`LocationSet::of_station_rows` for the
  stations table, `DerivedLocations::merge_table` for each per-table
  observation query). Exactly `max_locations` is complete. Mode B
  (`orphan_fallback`): a cut reporter list is `LocationsCut::Stations`; a cut
  registry is `LocationsCut::Registry` only when some reporter found no
  registry row, else nothing served is missing and nothing is flagged.
  `fetch_*_rows` call those helpers and the tests call the same ones: keep
  the cap logic in them, not inline in the async fetch.
- The `LIMIT` is an integer literal from the validated `usize`, NOT a `$N`
  bind: Postgres plans a bound LIMIT in a generic plan as 10 % of the rows,
  and after five executions of these per-refresh prepared statements that
  could switch the `DISTINCT ON` scan to a plan chosen for a tenth of its
  rows — the statement-timeout failure class of #435/#438. Keep it a literal.
- Truncation is visible: `PostgisEngine::live_health()` folds it into
  `LiveHealth::LocationsTruncated` (degraded, `LocationsCut::reason` names
  the cap and which read; an unreachable DB wins), the
  `postgis_locations_truncated{collection}` gauge, a Grafana stat, and a
  WARN on the refresh that first cuts the list. Every `/health` string comes
  from `LiveHealth::degraded_reason`.
- A cut list is still served, so it is **live-only**: the load/reload
  snapshot keeps it `ready` (`admin::postgis_load_status`, degraded only for
  an unreachable DB) and `effective_health` overlays the cut. Recording it in
  the snapshot made a later outage show the cut instead (an `Unreachable`
  verdict keeps a recorded error) and would fail reload's zero-`ready` guard
  when every collection is cut.
- Sizing is measured, not guessed: `metadata::tests::footprint` counts the
  snapshot's heap (≈ 613 B a station with three properties; the README has
  the table and the /locations, Features, refresh and mask-budget costs). If
  a new snapshot field grows per station, rerun it with `--nocapture` and
  update the README numbers; the test fails past 1 KiB a station.

## Metadata cache & health (#110, #441, #445)

- `ArcSwap<CollectionMeta>` holds stations, parameter descriptors, temporal
  extent, spatial bbox. Synchronous bootstrap at construction, then
  `poll_loop` refreshes every `metadata_refresh_secs` (default 300) on the
  background runtime (spawned at boot AND on reload; `shutdown()` on
  reload). A failed refresh WARNs and keeps the previous snapshot — never
  empties the cache, and does NOT flip health.
- **The snapshot before the first refresh is `CollectionMeta::build` over no
  rows** (`CollectionMeta::empty`), so whatever the config alone determines
  is served from construction even when the database is unreachable at
  boot: the EDR parameter descriptions (#1072: labels, units,
  `observedProperty`; without them the collection document lists no
  `parameter_names`), the seeded filterables (below) and the events shape's
  `extent_bbox`. Stations, the extents read from the database and the
  events TIME steps stay empty until a refresh lands.
- **Features `filterables` = the configured `stations.property_cols` ∪ the
  names the cached rows carry** (#1024). `MetadataCache::new(cfg)` seeds them
  at construction, so an empty stations table or a failed first refresh
  (database unreachable at boot) still accepts `territory=FI`: 200 with zero
  features, never a 400 that lasts until the first row loads. Every stations
  row carries every property column, so the union adds nothing once data is
  in. The observations-only mode and the events shape have no stations table
  and seed nothing; in mode B the orphans carry no properties, so a filter
  matches registered stations only. Snapshot assembly is
  `CollectionMeta::build`, pure and unit-tested without a database; keep new
  per-refresh derivations there, not in `refresh`.
- **The temporal extent ends at now (#1139).** `fetch_temporal_extent`
  reads `MIN`/`MAX` unbounded, one statement as before, and takes `now`
  after the pool checkout. Only when that `MAX` is after `now` and the `MIN`
  is not does it read again bounded at `now`
  (`build_temporal_extent(cfg, Some(now))`); a `MIN` after `now` leaves no
  extent without a second statement. Both statements aggregate the bare
  column and convert the result (`(MAX(col) AT TIME ZONE tz)` for a naive
  column), and the bound compares the bare column against the converted
  bind, so a btree led by the time column answers both as index probes;
  converting inside the aggregate scans the table. Do not fold the bound
  into one statement with `FILTER` either: PostgreSQL's `MIN`/`MAX` index
  optimisation skips filtered aggregates. `CollectionMeta::future_latest`
  keeps the `MAX` only when it is more than `FUTURE_LOG_GRACE` (10 min)
  after `now`, so a slightly fast ingest clock does not toggle the log;
  `refresh_metadata` logs its transitions only (WARN when it appears, INFO
  when it clears). Every location advertises the collection's extent.
  Known limitation: a naive column in a zone with daylight saving time is
  bounded in its own local time but judged in UTC. In the repeated autumn
  hour PostgreSQL reads an ambiguous local time as standard time, so rows
  from the hour's first pass read back an hour late: the extent can end up
  to an hour after `now`, and the WARN/INFO pair can fire once around the
  change. `timestamptz`, or a naive column holding UTC, has no such hour.
- **Live ping:** `poll_loop` runs `SELECT 1` every 30 s (2 s deadline) on a
  **dedicated** connection (not the shared pool — a busy pool must not
  masquerade as DB-unreachable), flipping the collection ready⇄degraded.
  `engine.live_health()` is the `/health` authority: the ping's verdict plus
  a truncated station list (above); the handler overrides the boot snapshot
  with it for postgis collections (`admin::apply_postgis_live_health`), while
  a `failed` collection (couldn't construct) has no engine and keeps its boot
  status.
- Metrics: `postgis_up{collection}`, `postgis_locations_truncated{collection}`,
  `postgis_pool_*{pool_key}` gauges (`pool_label`, else `PoolKey::label`, a
  pinned hash: `/metrics` can be public, so never the DSN's user, host or
  database, #586; `get_or_create` logs hash and database once at INFO), `postgis_metadata_refresh_seconds`, and
  `postgis_{metadata_refreshes,metadata_refresh_failures,pings,
  ping_failures}_total` counters (process-global with
  rebaseline-on-reset delta tracking, since engines reset on reload — keeps
  `rate()` working). Per-query histograms are deferred (#444).

## Data-shape rules

- **Response budget model (#498):** the gate on query size is
  `MAX_RESPONSE_VALUES` (500k values ≈ stations × parameters × timesteps),
  charged as rows arrive — NOT a flat station cap. Its purpose: "many
  stations × one timestep" and "one station × a year of 10-min data" both
  fit; "everything × everything" is a 400 whose message names the numbers
  and the dimension to narrow. Every breached cap is
  `DataServerError::QueryTooLarge` → HTTP 400, never `Engine` (the API
  layer hides that behind an opaque 500 — that misread a too-large polygon
  as a server fault in production).
- **A station area is bounded by coverages, not only values (#1501).**
  An area answers a `PointSeries` coverage per station, and an instant
  leaves each one value, so the value budget does not bound it:
  stations-in-polygon `MAX_STATIONS_IN_POLYGON` is
  `ds_core::feature::MAX_AREA_POINT_COVERAGES + 1` (100 001), the rows both
  prefilters fetch (the SQL `LIMIT` of `build_stations_in_polygon`, an
  integer literal from the constant, never a bind; the in-memory `.take`
  of `stations_in_polygon`), and `check_station_count` refuses a full batch
  through `ds_core::feature::check_area_station_count`, a `QueryTooLarge`
  naming the cap, before any observation statement runs. It counts matched stations, data or not:
  that refuses some answers that would have fit, as the events statement
  does, but reads nothing first. Still well above any network (#1062
  raised it from 10 001, which made "every station at 06 UTC" a 400 on a
  20 000-station network, to a 200 000 memory guard). A request holds
  about 300 bytes a station before any row (≈ 30 MB at the cap) and then a
  coverage per station with data, of the order of a kilobyte each before
  serialisation. `/locations` is not bounded by it: `max_locations`
  (above) is its own cap.
- Supporting caps: fan-out
  `MAX_AREA_QUERIES` 20k statements (stations × params for `per_parameter`),
  **fan-out path only**; locations `LIMIT max_locations + 1` (above);
  nearest-station `LIMIT 1`.
- **An events area is bounded by events, not values.** Each event is a
  `Point` coverage of its own, so the value budget does not bound it:
  `events_area_allowed(values_per_row, cap)` is the cap, for every request
  `ds_core::feature::MAX_AREA_POINT_COVERAGES` (100 000), or the value
  budget's quotient where an event carries enough parameters to bind
  first. `build_events_area`'s `LIMIT $4` is that plus one, so a window
  holding more reads one row past it and is the 400
  (`events_budget_exceeded`, naming the event budget), checked before any
  row is decoded. The cap is a parameter only so the DB test can bound by
  a small one: `events_area_within` and `events_area_statement_within`
  are doc-hidden test hooks; `EdrEngine::query_area` and
  `events_area_statement` always pass `MAX_AREA_POINT_COVERAGES`.
- **Two area paths (#1062), one result** but for the two edge cases
  below. `query_area` picks with
  `area_path`: **set-based** for a `datetime` window of at most
  `SET_BASED_MAX_WINDOW` (12 h, the longest window the timing table
  measured; set-based won at every size there; an instant and each instant
  of a `datetime` list, which the API queries each on its own, are within it) and for a longer
  window the fan-out could not run (over `MAX_AREA_QUERIES`, so the value
  budget decides); the **fan-out** otherwise and without `datetime`. The
  threshold is a window, not stations × steps: both paths pay per station,
  so what decides is the steps per station, and the engine does not know a
  collection's cadence. Re-run the timing table `tests/db.rs` prints
  before raising it.
  - **Risk of the long-window routing:** a long window over more stations
    than the fan-out may take used to be the statement-count 400 before
    any SQL ran. Set-based, it is one `ORDER BY <fk>, <time> LIMIT
    budget plus one` statement, and its 400 is cheap only when the planner
    stops at the LIMIT: an ordered scan of the `(<fk>, <time> DESC)` index
    (`= ANY` on its leading column) under an incremental sort. Without that
    index, or with a bitmap scan and a full sort, it reads every row in the
    window and can reach the role's `statement_timeout`, a 504 (below). The
    timing test prints each path's time to that 400 for a week over 20 000
    stations, and the statement's `EXPLAIN ANALYZE`.
  - Set-based (`build_area_set`, `run_area_set`): one statement per
    observation table (`long`/`wide` one, `per_parameter` one per
    parameter) with `<fk> = ANY($1)` bound to the station ids (one shared
    `SqlParam::SharedTextArray`), rows led by `<fk>::text AS mc_station`,
    `ORDER BY <fk>, <time>`, `LIMIT $N` rewritten to the remaining budget
    plus one before each statement. Streamed (`query_raw`) and charged per
    row; the crossing row is the 400. One connection and one
    `fanout_limiter` permit, so the pool headroom holds across both paths.
  - The polygon test is unchanged: SQL `ST_Within` in stations-only mode,
    the cached set in modes A/B; both paths take the same station list,
    each id once (`distinct_stations`: a stations view without a unique id
    would otherwise make the fan-out answer a station twice).
  - Where the paths differ (documented on `run_area_set`): set-based has no
    per-station row cap (the budget bounds the whole response), so a
    station over `MAX_OBSERVATION_ROWS` in the window is served there and
    is the fan-out's 400; and set-based matches rows to stations by
    `<fk>::text`, so a `citext`-like key whose text spells an id
    differently from the request drops those rows with a WARN, where the
    fan-out keeps them.
  - **One decoder for every path** (`RowDecoder`): the single-station,
    fan-out and set-based statements select the same columns in the same
    order (`StationSelect` in `query.rs`), set-based rows offset by one
    (`first_observation_column`), decoded by position into `StationRows`,
    coverages assembled in station-list order. Keep it that way: the DB
    tests pin both paths to identical values in identical order.
- Observation `LIMIT` is a **bind** (`LIMIT $N`, `SqlParam::Int`,
  `BuiltQuery::{row_limit,set_row_limit}`), not a literal: single-station
  paths (position/location) rewrite it to the remaining budget per query
  (long series work); area fan-out queries pin it to
  `MAX_OBSERVATION_ROWS` 10_001 per station×parameter so the concurrent
  transient buffer stays ≤ width × cap. `values_per_row` weighs `wide`
  rows (one row = one value per selected column) against the budget.
- **Area fan-out is concurrent** (#115): `stream::iter().buffered(n)`,
  `n = clamp(pool max_size − 2, 1, 16)`, AND a **process-global
  per-pool-key semaphore** (`fanout_limiter`) holds that width across ALL
  concurrent area requests and map-layer fills — the pool is shared
  per-DSN across collections, and per-request widths alone let two
  simultaneous fan-outs jointly drain it. Permit acquired before the
  pooled connection, always in that order (no circular wait). One pooled connection per in-flight
  station, station order preserved, first error cancels the rest. Never
  make it unbounded and never re-serialize it — 8k stations × ~2.4 ms
  sequential was ~20 s. A 200 can never exceed the value budget; transient
  pre-400 DB work may overshoot by ≤ width × `MAX_OBSERVATION_ROWS` rows
  (documented on `run_area_fanout`).
- **Time-zone columns:** `time_col_tz` is required when `time_col` is
  `timestamp without time zone`. The WHERE clause wraps the BIND
  (`$N AT TIME ZONE '<tz>'`) so the column index stays usable; the SELECT
  list wraps the COLUMN to emit `timestamptz`.
- **Every `ORDER BY` and `DISTINCT ON` names the table's column (#1446).**
  The select lists emit `... AS time` (a naive column's converted
  expression) and `<id>::text AS id`, and PostgreSQL resolves a bare
  `ORDER BY "time"` or `"id"` to that output column: an order no index
  provides, so the statement sorts its whole window before the `LIMIT`, and
  in a zone's spring-forward gap not the order the WHERE bounds read.
  Observation statements alias the table `mc_obs` (`OBS_ALIAS`), events
  statements `mc_events` (`EVENTS_ALIAS`); the stations table is named in
  full (`"schema"."table"."id"`), never aliased, because `where_clause` may
  name it. `query::tests::ordered_statements_name_their_columns_through_the_table`
  checks every ordered builder; keep a new one in it.
- **Database errors (#1446):** `map_pg_error` logs the SQL template and the
  database's error at WARN and answers SQLSTATE 57014 (`query_canceled`:
  the role's `statement_timeout`) `DeadlineExceeded`, a 503 with
  `Retry-After: 1` (EDR's 504); any other error is the opaque 500. Every
  request-path statement goes through it. A request before a refresh
  validated the tables (`require_validated`, pending) is
  `ResourceExhausted`, a 503, logged at WARN; a confirmed schema mismatch
  stays the 500. A pool checkout that fails is still the 500; one still
  waiting at the request deadline is `DeadlineExceeded` (above), and one
  the pool's wait timeout ends `ResourceExhausted`, a 503.
- No data in window → `LocationNotFound` → 404 (an empty PointSeries fails
  CoverageJSON validation).
- Supported `pg_type`s for `property_cols`: `bool`, `int2/4/8`, `float4/8`,
  `text`/`varchar`/`bpchar`/`name`, NULL. Others (arrays, json, enums,
  numeric, timestamp-typed properties) are rejected at refresh time.
- **Value filters (#1210):** `[[postgis.parameters]]` `valid_range =
  [min, max]` (inclusive) and `missing_values` (at most
  `POSTGIS_MAX_MISSING_VALUES` = 16), both optional, checked by
  `PostgisParameterConfig::check_value_filter` at config load and again in
  `resolve` (`ValidatedParameter::filter`). `valid_range` is a `Vec<f64>`
  checked for exactly two numbers: a TOML parse into `[f64; 2]` silently
  drops a third. The builders select a rejected value as NULL in SQL,
  `CASE WHEN <v> >= $a AND <v> <= $b AND <v> <> ALL($c) THEN <v> END` with
  `<v>` the `::double precision` cast and every bound and the sentinel array
  a bind, so every consumer treats the row as a NULL row: EDR series keep
  the time, the station map's `LatestValues` and a station grid's `latest`
  pass over it. Do not move the test to `WHERE` (it would drop the time from
  a series) or into Rust after decoding (the decoders and the frame
  reduction would each need it). Station statements put the filter binds
  after the `WHERE` clause's and before the `LIMIT` (`limit_param_idx`
  follows); `build_events_area` puts them after its fixed `LIMIT $4`. `long`
  branches per filtered key on the parameter column (`CASE WHEN <param> =
  $k THEN … ELSE <v> END`). Without a filter the SQL is unchanged. Not
  filtered: the station map fingerprint (it hashes raw values, so a late
  sentinel row redraws an unchanged frame), the temporal extent and the
  derived location list (they count filtered rows), and the events
  attributes `cloud_indicator_col`/`peak_current_col`. Sentinels compare as
  `double precision`: a `real` -999.9 is not the TOML -999.9.
- Do not `map_err(|_| …)` away the underlying Postgres error — surfacing
  the real error is tracked in #436; swallowing it hid a production
  misconfiguration.

- Event-source detection coverage (#621) is `observations.coverage_bbox`,
  optional and independently validated. `EventSource::covers` checks full
  containment; absent config returns unknown. Never substitute `extent_bbox`
  or observed strike positions: neither guarantees detection coverage.
- **GetFeatureInfo picks on the events shape (#1100).** `pick_events` reads
  the map's window (`resolve_window_end`, `(end − window, end]`) inside
  `maps::pick_region`: the picked pixel grown by the strike disc the map
  draws, the pixels `disc_covers` reaches it from on the map's grid
  (`FeaturePick::grown_ring`), and its copy a turn back across ±180. A click
  anywhere on a drawn disc finds the strike. `disc_covers` is the one home
  of the disc's shape: `splat_strikes` and the pick both use it, so never
  copy the radius. One `build_events_pick` statement: `count(*) OVER ()`
  gives the total before `LIMIT`, attribute columns use `mc_` aliases, and
  value filters apply as in EDR. It runs through `run_single_query_sync`
  (`block_in_place` on the query runtime), never `maps.rs`'s
  `spawn_blocking` bridge. Station layers do not pick. A picked event's id
  is the bare `id_col` value WMS clients read; its properties are the
  Features ones plus `feature_id` last, its `<id>@<time>` key
  (`EventRecord::into_picked`, #1446), so a client can read it back at
  `/items/{featureId}`. Never change the pick's id itself.
- **An events frame's version is `maps::frame_version` (#1421, #1432)**,
  the one value `content_version_for` reports and the strike-window cache
  keys on (`maps::window_key`): `0` once the frame ends an hour or more
  before the snapshot's newest strike (settled; the only `immutable` frame,
  its key kept over every later refresh), else the newest strike's time in
  microseconds (never `0`), so each refresh that brings a newer strike
  reads an unsettled frame again, and `1` before any strike. From the
  snapshot, never a query. Settling always changes the key, so a window
  read before a frame settled is never the one it draws `immutable`. Never
  key the window or report the version any other way: they would drift.
  `maps::frame_window` is the window both the frame and the pick read.

## Features on the events shape (#503)

- One feature per event, read per request (`event_features`,
  `event_feature` in `engine.rs`). `reads_on_request` is true, so
  api-features runs both on the shared query runtime under its admission
  and deadline (`api-features/src/executor.rs`); `run_single_query_sync`'s
  `block_in_place` is valid there. Never answer them from a request worker.
- **One column layout, one decoder.** `query::event_projection` is the
  pick's and the Features statements' select list, and `EventRecord`
  decodes it for both, so GetFeatureInfo and `/items` report an event the
  same way (`time`, parameters filtered as in EDR, `type`,
  `peak_current_ka`). Add an event property there, never in one caller.
- **Keyset, never offset.** Order `time DESC, id::text COLLATE "C" DESC`
  (`id_byte_order`: any id type, one byte order in ORDER BY and the
  cursor predicate). A page starts after the cursor's key
  with `time <= t AND (time < t OR id < k)`: the bare-column time bound is
  the index range, the `OR` only resolves ties. The key `(time, id)` must be
  unique and the id never NULL, as a hypertable's key is; a duplicate or
  NULL id at a page boundary is skipped. `offset > 0` is a 400.
- **Name the order's time through the table alias** (`mc_events."time"`),
  as every ordered statement does (Data-shape rules, #1446): a bare
  `ORDER BY "time"` would sort every page's whole window.
- The feature id and the cursor are the same string, `EventKey`:
  `<id>@<time>`, RFC 3339 UTC `AutoSi`, so a microsecond time round-trips
  exactly; parsed at the last `@`. **One event, one id:** `EventKey::parse`
  takes only the string `Display` writes back (no `+02:00` or `.000Z`
  time) and no NUL, which no PostgreSQL text bind holds (it was a 22021
  database error, a 500). An integer id is bound only in its own form
  (`017`, `+17` are no `bigint` id), and `event_feature` 404s a row whose
  id is not the one asked for (a padded `char(n)`). A rejected id is a 404
  and a rejected cursor a 400, both before any query.
- **`/items/{featureId}` is a primary-key lookup, never a scan**
  (`run_event_by_key_sync`). It prepares `time = $1 AND id = $2` on the
  bare id column, so PostgreSQL types `$2` as the column, and binds the id
  in that type for `int2/4/8` and text-like columns: both columns are the
  `(time, id)` index condition. An id the type cannot hold (`abc` for a
  `bigint`) is a 404 without executing. Any other id type (`uuid`,
  `numeric`) runs `EventIdMatch::Text`, the id compared as text after the
  time column's index probe. The DB test pins the plan's `Index Cond`.
- **No count, ever (#503).** `number_matched` is `Some` only on a first
  page that holds every match (no cursor, no next page: it is the page's
  length) and `None` on every other page; api-features then leaves
  `numberMatched` out. Do not add a `COUNT`: a valid paged request must
  never fail or slow down for one.
- `bbox` is `&&` against `ST_MakeEnvelope` binds, edges included; west >
  east is two envelopes split at ±180. Without `datetime`,
  `events_default_range`, the one home of the window EDR's area query
  uses too. `default_datetime(now)` names that window for api-features,
  which passes it explicitly on every page of a chain: the engine's own
  fallback slides with the clock, and a chain that relied on it lost its
  oldest events (#503 review). Keep both on `events_default_range_at`.
- `number_items` is `None` (no table count; `feature_count` is the cached
  stations, `0`), `temporal_extent` the snapshot's, `filterables` and
  `sortables` empty. EDR `items` is not wired for events (`admin.rs`
  `edr_items_engine`): it pages by offset.

## Database tests (`tests/db.rs`, #1062)

- The only tests that run SQL. They read `MC_TEST_POSTGIS_DSN` (a
  superuser: they create the `postgis`/`timescaledb` extensions and their
  own `mc1062_*` schemas, dropped first) and skip with a printed line
  without it, unless `MC_TEST_POSTGIS_REQUIRED=1`, which fails instead.
  CI's `.github/workflows/postgis-db.yml` runs them against a
  `timescale/timescaledb-ha:pg17` service container with both set, on PRs
  touching engine-postgis, its path dependencies (ds-core, ds-poll,
  ds-cache, ds-render), api-edr, engine-station-grid and ds-executor (a dev-dependency
  and its executor, #1210), `Cargo.toml`, `Cargo.lock` or the workflow, and
  on every main push. `cargo test` elsewhere skips them.
- They go through the public load path (`PostgisEngineConfig::resolve`,
  `PoolRegistry`, `PostgisEngine::new`, `refresh_metadata`) and the area
  query (`query_area_on` forces a path), one shape per test: `long`
  stations-only, `wide` mode B with a naive-UTC column, `per_parameter`
  mode A. 20 000 synthetic stations; nulls, missing rows and stations
  without data in a window are deliberate.
- `station_map_{long,wide}_shape` (#1063, `mc1063_*` schemas) render the
  station layer through `MapEngine::get_raster_tile` on a blocking thread:
  latest value within `max_age`, no marker without one, a late row moving
  `content_version` and then drawn, `draw_missing` nodata markers.
- `events_frames_follow_late_strikes_until_settled` (#1432,
  `mc1432_events`) renders the lightning layer the same way: a strike
  written late into an unsettled frame is drawn from the refresh that
  brings a newer strike (a refresh without one keeps the version and the
  read), a settling frame is read again under version `0`, and later
  refreshes keep it.
- `value_filters_{long,wide,per_parameter}_shape` (#1210, `mc1210_*`
  schemas): a sentinel inside the range, an out-of-range value and NaN are
  null in the location query's and both area paths' series with their times
  kept; the station map frame and a `StationGridEngine` built over the
  engine, as the server wires one, use the latest valid value and leave out
  the station without one; without filters the same rows read back as
  stored. `value_filters_events_shape`: a `real` peak current, out of range
  or the sentinel, is null on its event.
- `events_area_answers_are_bounded_by_events` (`mc_events_bound`), bounded
  by a cap of 100 (`EVENTS_CAP`) so it holds few rows: a window holding
  more events is the 400 naming the event budget, the statement the
  engine runs for it (`events_area_statement_within`) returns one row past
  the cap, and a window holding exactly the cap is answered whole, newest
  first. A request's statement reads one row past
  `MAX_AREA_POINT_COVERAGES`, and the same window is answered whole.
- `station_areas_are_bounded_by_coverages` (#1501, `mc1501_station_cap`):
  `MAX_AREA_POINT_COVERAGES + 10` stations from one `INSERT … SELECT
  generate_series`, a `long` table reporting them all an hour before `t0`
  and every 10 000th at `t0`. In stations-only mode and both
  observation-derived modes, `EdrEngine::query_area` and `query_radius`
  over every station at `t0` are the 400 naming the cap, though ten
  stations report; a polygon of exactly the cap answers those ten; the
  stations-only prefilter statement returns `MAX_STATIONS_IN_POLYGON` rows.
- `events_area_polygons_are_parsed_first` (#1494, `mc1494_events`): the
  keyword in any case, standard spacing, an open ring, the bbox form and a
  radius answer as the canonical polygon; a three-pair ring is an answer;
  what the parser refuses (`POLYGON Z`, `EMPTY`, a bad number, out of
  range, too long) is its own 400; the 170,10,-170,20 seam box finds the
  events on both sides of ±180 only. `check_shape` checks the same
  spellings and refusals for every station shape.
- `events_features_shape` (#503, `mc503_events`): Features on a naive-UTC
  table keyed `(time, id)`. Paging two at a time visits every event once
  with a boundary inside a three-way tie whose ids order differently as
  text; `numberMatched` only on a first page holding every match; `bbox`
  edges and the 170,10,-170,20 seam box; an instant and an open
  `datetime`; the default window against rows written at `now()`; each
  feature read back by its id, a microsecond time, a malformed `bigint` id
  as a 404, and the by-id statement's plan an `Index Cond` on the
  primary key. `events_feature_by_a_uuid_key` (`mc503_uuid`): the text
  fallback for an id type with no bind of its own.
  `events_features_default_window_chain` (`mc503_chain`): a chain on the
  named default window, events inserted between pages, each visited once.
- `tests/support/order_and_timeouts.rs` (#1446, `mc1446_*`):
  `naive_time_orders_by_the_table_column` stores rows in a
  `Europe/Helsinki` spring-forward gap, the only ones whose converted times
  order differently from the column, and checks that the events area, pick,
  window and Features page keep the same newest strike, and that no plan of
  those or the station statements sorts by a conversion while the bare-name
  form of each does. `a_statement_timeout_is_the_deadline`: a DSN
  `statement_timeout` and a view whose geometry sleeps, empty while the
  refresh validates it, make the area and Features reads
  `DeadlineExceeded`.
- `tests/support/request_deadline.rs` (#1500, `mc1500_*`): a view whose
  function sleeps 20 s on a marked row. The events area (one connection)
  and the station area fan-out (three, all running) under a 1.5 s
  deadline answer `DeadlineExceeded` at it; the backends seen running in
  `pg_stat_activity` are gone within seconds (canceled, and discarded: a
  recycled connection would stay connected idle); the next query under a
  deadline answers. The fan-out collection sets its own `pool_label` so its
  fan-out limiter's width is its own.
  `a_station_frame_fill_ends_with_the_grace_after_its_render`
  (`mc_fill_frame`) and `an_events_window_fill_holds_a_fanout_permit`
  (`mc_fill_events`), each on a pool of three (one permit): a map fill's
  running statement is stopped at the deadline plus `MAP_FILL_GRACE` and
  its backend gone; a second events window waits for the permit only until
  its own deadline and starts no statement; the next frame draws.
- The timing test prints both paths by stations × steps on a TimescaleDB
  hypertable, each path's time to the value-budget 400 for a week over
  20 000 stations, and that set-based statement's `EXPLAIN ANALYZE`. It
  never fails on a number; without TimescaleDB it prints that it skipped.
  Run with `-- --nocapture --test-threads=1`.

- Advisory audit tests in `tests/support/{privileges,indexes}.rs` share read-only
  role fixtures and capture lifecycle diagnostics. They use a disposable DB,
  run serially, and restore temporarily revoked catalog privileges even after
  assertion failures. Keep the shared pool-wait test covering both audits.
