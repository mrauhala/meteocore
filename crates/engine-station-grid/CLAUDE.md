# engine-station-grid crate — Claude Instructions

A derived collection (`engine_type = "station-grid"`, #1082): one time slice
of a station collection's observations interpolated on the fly onto a
regular CRS84 analysis grid, served through WMS, Maps, Tiles and EDR. Read
the root `CLAUDE.md` first — Critical Rules 5–7 and 9–10 apply.

## Architecture: a DERIVED collection

- The engine wraps the `Arc<dyn EdrEngine>` of its **source**
  (`[collections.station_grid] source = "<id>"`), a CSV, BUFR or PostGIS
  stations collection (`EngineHandle::station_source` in `server/src/
  admin.rs`, whatever APIs the source lists). The server wires it in a
  third pass, after the nowcast pass; it never grids a derived collection.
  It is reused across a reload only when its config is unchanged AND its
  source, `elevation_source` and `land_mask_source` collections are reused
  (a CSV source never is), because it holds their `Arc`s
  (`admin::reusable_collections`).
- A slice is ONE EDR area query over the grid's search box
  (`GridGeom::query_bbox`: the grid widened by the search radius, across the
  seam or to every longitude at a pole) with the window `[t - max_age, t]`;
  each station's latest finite value in it is used (`source.rs`). A PostGIS
  source has already turned the values its parameters' `valid_range` and
  `missing_values` reject into nulls (#1210), so a missing-value code never
  reaches a slice; do not filter again here. That is
  the set-based "every station at one time" read (#1062). CSV caps an area
  query at 500 stations — a demo source; BUFR and PostGIS at 100 000
  (`ds_core::feature::MAX_AREA_POINT_COVERAGES`, counted inside the
  polygon before any observation is read, #1501), and their value budgets.
- Analysis times: every `cadence`, or without one the source's
  `EdrEngine::observation_instants` (#1206): CSV and BUFR list every
  distinct instant from their in-memory snapshots, off-hour reports
  included; PostGIS lists none, so it needs a `cadence` (load error). The
  hook is an O(1) `Arc` read by the station grid alone. Never switch it to
  `get_available_times`: the API layers publish that as the source's
  temporal `values`, which would change the CSV/BUFR collection JSON.
- `geometry`, `interpolate`, `kdtree` and `residuals` are dependency-free
  pure functions — keep them that way. `compute` owns the cache, budget and
  pool; `engine` owns the axis, the version, the poll loop, `MapEngine` and
  `EdrEngine`; `features` owns the `FeatureEngine` over the residuals;
  `correction` (with `rasters` and `inventory`) owns the terrain, the mask
  and the exclusions.

## Methods (interpolate.rs)

- Distances are great-circle on `EARTH_RADIUS_M`, from a 3-D k-d tree over
  unit vectors: chord order is great-circle order, so the antimeridian and
  the poles need no special case. `chord_to_m` is the haversine distance
  (pinned against `ds_core::geo::great_circle_distance_m`).
- IDW `d^-p`; ADW `exp(-d/x0)^m × (1 + a_k)`, the angular term computed from
  tangent-plane directions at the target (defined at the pole); nearest.
  Weights are scaled by the nearest station's, which leaves the estimate
  unchanged and keeps ADW from underflowing. A station within 1 mm of the
  target is its value. Ties in the neighbour search go to the lower index;
  the slice is sorted by position first, so the source's order never
  matters.
- `tests/reference/idw_adw_reference.py` is an independent stdlib
  implementation (haversine, compass bearings) over `testdata/weather.csv`;
  `tests/integration.rs` pins its output to 1e-4 °C (the grid is `f32`).
  Re-run it when changing a method and update the pinned values only with a
  reason.

## Cache-correctness contracts (do not weaken)

- `get_raster_tile` and `resolve_time` both snap with `select_time`
  (latest-not-after, #507). No analysis time ⇒ an empty tile AND
  `resolve_time` = `None`, so no no-TTL cache keeps it.
- **content_version** moves when an analysis's input fingerprint differs
  from the one recorded for that (parameter, time): every computation
  records it (`Inner::observe`), and the poll re-reads the latest
  `precompute` times each cycle. The version is collection-wide (the trait
  has one value): a revision re-keys every time's map tiles. It starts at
  1, never 0, so explicit-`TIME` responses revalidate. The grid cache keys
  on the time's own revision instead, so only the revised time's grid is
  computed again and the other tiles re-render from cached grids.
- **Older times** (#1206, `engine/recheck.rs`): after the pre-compute, each
  poll re-reads at most `RECHECK_PER_CYCLE` (8) times older than the
  `precompute` window whose grid the cache holds, newest first and
  round-robin across cycles (Critical Rule 9: a cap per cycle, never one
  read per cached grid). A revision moves the time's revision and the
  version through `observe` and computes the new grid ahead (background
  admission); an unchanged one touches nothing. Selection uses
  `contains_key`, never a get, so a re-check never keeps a grid warm. With
  K such grids a revision is found within ⌈K / 8⌉ polls. No request reads
  the source to look for a revision. An older time whose grid left the
  cache is not re-checked: its next request reads the source, but map tiles
  rendered from it stay in the no-TTL caches until the version next moves.
- Grid cache key: (engine epoch, parameter, time, revision). The
  epoch is unique per engine construction and stands for the source, the
  method config and the terrain and mask, sampled once per engine;
  `shutdown` evicts its grids. A grid lives under the
  revision of the input it was computed from (`compute::store`): a
  computation that finds a revision itself fills its claimed key's waiters,
  then moves the entry to the new revision, so the next request hits
  (#1206). Never key a stored grid on the revision read before the compute.

## Corrections (#1206, correction.rs, rasters.rs, inventory.rs)

- **Terrain and mask are other collections, named by id**
  (`elevation_source`, `land_mask_source`): a non-derived raster
  `MapEngine` (`EngineHandle::raster_source`), whatever APIs it lists. No
  file path, no engine-to-engine crate dependency. The server resolves them
  in the station-grid pass (`admin::station_grid_auxiliary`) with the
  source's station inventory (`EngineHandle::edr_items_engine`) and builds
  the engine with `new_with`; `new` fails a config that names either.
- **Sampled ONCE per engine, by the poll**, never at load or on a request:
  `get_raster_tile` with `OutputCrs::Wgs84` over the grid's box at
  `nx × ny`, so each pixel centre is a cell centre (`project_node` at
  `(i + ½)/width`); a box across 180° goes unwrapped, `east > 180`, as the
  map APIs pass it. The terrain covers the grid widened by whole cells to
  the search radius (`rasters::dem_grid`), for stations outside the grid.
  Units only from the collection's metadata: heights `m`/`km`/`ft`/`gpm`, or
  geopotential `m2 s-2` in any spelling (an NWP surface `z`, served in
  m² s⁻² since #948), read as Φ / `ds_core::geopotential::STANDARD_GRAVITY`,
  the gpm a derived `gh` serves (never a second 9.80665), a
  mask `1`/`proportion`/none (inside from 0.5) or `%` (from 50); anything
  else, or several parameters without `*_parameter`, is an error, never a
  guess. Their bytes count with one grid against the cache at load.
- **No analysis time until the terrain and mask are sampled and the
  inventory read** (`Corrections::ready`, checked in `build_times` before
  either axis, `cadence` or `observation_instants`): an empty tile and
  `resolve_time` None, EDR 404, health degraded with `waiting_for()`; the
  poll retries every 5 s. Never compute or serve an uncorrected or unmasked
  grid; `prepare`/`finish` refuse (`ResourceExhausted`) if they ever run
  before.
- **Every read goes through `Inner::read`** (`source::fetch` then
  `Corrections::prepare`): a request's compute, `read_ahead` for the
  pre-compute and the older-time re-checks alike, so exclusions and heights
  move any time's fingerprint. Never call `source::fetch` directly.
- **Lapse rate**: `prepare` keeps each station's observed value and its
  reduction `Γ·z_station` (`Slice::reduction`); the grid interpolates
  `Slice::interpolated()` and `finish` adds `Γ·z_cell` per cell (one pass on
  the pool, never per output pixel); terrain nodata ⇒ nodata. Γ defaults to
  −6.5 K/km ONLY where the source's metadata identifies air temperature
  (`identifies_air_temperature`: CF `standard_name`, or an
  `observed_property` that is not just the parameter's name). Never decide
  from a parameter name; dew point gets no default. A station's height is
  the `elevation` its inventory states, else the terrain at its position;
  neither ⇒ left out of corrected parameters. Per-station logs are bounded
  (`MAX_LOGGED_STATIONS`): a ship is at a new position every report.
- **Mask** is applied in `finish`, before the grid is cached, so maps and
  EDR read the same masked grid. Stations are never filtered by it, and it
  removes no residual.
- **Inventory** (heights, `exclude_where`) is the source's existing
  `FeatureEngine`, read by the poll when its `data_version` moves, matched
  to slice stations by position (`inventory::key`, 1e-6°): the EDR area
  answer carries no station id. `prepare` folds the stations left out and
  the heights used into the slice fingerprint, so an exclusion or height
  change is a revision (content_version moves) like a late report.
- `tests/reference/lapse_rate_reference.py` (stdlib) pins the valley
  analysis and the corrected residuals in `tests/corrections.rs` (1e-4 /
  1e-9).

## Execution (compute.rs) — never on a request worker

- Request misses: claim the grid's fill guard (single-flight), reserve its
  bytes (`[memory.caches] station_grid_compute`, fail-fast `ResourceExhausted`), queue
  the job on the station-grid pool (its own multi-thread runtime,
  `MC_STATION_GRID_WORKERS` shared permits, job inside `block_in_place` so a
  PostGIS source's sync bridge finds a runtime) as `Queued::Request`, and
  wait until the request deadline. Not ready ⇒ `ResourceExhausted` (503,
  `Retry-After`); a job that has started keeps running and fills the cache
  for the retry. Never a partial grid.
- A request job carries its requester's deadline plus `REQUEST_GRACE` (2 s:
  the 503's `Retry-After: 1` and the retry's way back) as `not_after`. One
  still queued then is dropped unstarted (`compute::spawn` hands the job
  `Start::Dropped`): it reads and computes nothing and releases its
  reservation and fill guard, so the next request for that grid queues it
  again. Only a caller without a deadline (tests, a wrapping engine's poll)
  queues with `not_after = None`. Never queue request work that outlives
  its requester unbounded.
- **A request's wait never holds a runtime worker (#1617).** EDR queries
  and GetFeatureInfo run on the shared query runtime, and the source read a
  waited-for grid needs can need it too: a pooled PostGIS connection's I/O
  task runs on the runtime that opened it. Both waits (the queued job's
  channel, and another caller's fill of the key) go through
  `engine::off_worker`, `block_in_place` on a multi-thread runtime; with
  every worker parked instead, no grid arrives and each wait ends at its
  deadline. Put any new wait through it. Pinned by
  `tests/query_runtime.rs`, whose source reads through the query runtime.
- An EDR query queues every grid it needs before waiting for the first
  (`Inner::grids`), at most `MAX_QUERY_GRIDS` (96) analyses.
- A request that does not wait (`cached_grids_for`, Features `/items`
  without a deadline) queues at most `MAX_STARTS_WITHOUT_WAITING` (4)
  misses, with `not_after` = now + `REQUEST_GRACE`, and is
  `ResourceExhausted` at once; its other misses stay unclaimed for a retry
  to queue. Never send it through `grids_for`, which queues every miss.
- The poll (background runtime, `block_in_place`) reads the source itself
  and hands the slice to a pool job with BACKGROUND admission (half the
  budget stays for requests), queued as `Queued::Poll`: it takes the pool's
  one poll slot or a shared one, whichever frees first, so it never waits
  behind request jobs (at most `MC_STATION_GRID_WORKERS` request grids
  plus one more at once). Its admission still defers a pre-compute while
  requests hold more than half the budget; the next cycle computes it. It
  waits for each job: pre-compute is sequential per collection.
- Interpolation is one pass per grid on one pool thread — never per output
  pixel, never a per-request rayon fan-out. Maps sample the grid
  nearest-cell: separable axes for CRS84/Web Mercator (one `project_node`
  per row and column), `ProjectionGrid` for projected output
  (`build_2d_periodic` with the column period for a global grid, else
  `build_2d_within` over the footprint window with an unwrapped envelope).
- Load-time limits: ≤ 16 777 216 cells; one grid must fit the cache and
  one computation half the budget, else the collection fails at load
  (otherwise every tile would recompute it, or no request could). One
  check, `engine::check_sizes`, against the sizes the load being built
  gives them (`compute::cache_capacity_for_load`, `budget_for_load`,
  through `ds_cache::plan::keys::pending_bytes`, #1313): with nothing
  staged (boot, tests) the live sizes; with a reload's keys staged, the
  size `keys::set` then gives each, or in `[memory] mode = "auto"` where the
  plan sizes it, its live size clamped into a range. So a reload raising
  `[memory.caches] station_grid` loads the grid at once, and one lowering it
  or `station_grid_compute` rebuilds, and fails, only the live grids it no
  longer holds (`StationGridEngine::fits_the_load`, run by the server on
  each live grid).

## EDR

- Every query samples the cached grid the maps draw, at the cell under the
  point (documented in the api-edr README): position and GetFeatureInfo
  answer the value the map shows. Values are the stored `f32`'s shortest
  decimal (`value()`), still the same number.
- No `datetime` = the latest analysis time; an instant must be an analysis
  time (404 otherwise); an interval = every analysis time in it.
- Area: `QueryPolygon::fit_grid` at the analysis resolution (evenly coarser past the 1 M-value budget, #1436),
  masked; cube: native cells in the bbox, a regional grid's in its own
  order while side by side, else from the bbox's west edge, on past 180°
  across the seam (`ds_core::geo::ascending_longitudes`, #1679), or `resolution-x/-y` positions; both
  `[t, y, x]` with the `t` axis always present. No `z`.

## Leave-one-out residuals and Features (#1206)

- `residuals::leave_one_out` estimates each station of the slice at its
  own position through `interpolate::estimate_without`, which is the ONE
  per-target `estimate` a grid cell uses, with `exclude = Some(i)`: it asks
  the k-d tree for `k + 1` neighbours and drops station `i`. Never fork the
  method math for residuals; a change to `estimate` (a correction, a new
  method) reaches the residuals by construction.
- The estimate is formed from `Stations::value` (what the grid
  interpolates) and put back at the station's own offset:
  `estimate = observed + (ê − interpolated)`. Without a correction the
  offset is exactly 0. A lapse-rate corrected parameter's `Stations` are
  built over `Slice::interpolated()` (values less `Γ·z_station`) and
  `slice.stations` keeps the observed values, so the estimate is re-applied
  at the station's height and the residual is the reduced-space one.
  Excluded and height-less stations are not in the slice, so they have no
  residual. Pinned by `a_per_station_reduction_is_reapplied_at_the_station`
  and `tests/corrections.rs::residuals_with_corrections`.
- Residuals are computed in `Inner::compute`, with the grid on the pool,
  and stored in `AnalysisGrid::residuals` under the grid's key (`weigh`
  counts them). The per-parameter `Summary` (count, RMSE) of the latest
  analysis lives in `Inner::latest` beside the station count and feeds
  `station_grid_loo_rmse` / `station_grid_loo_residuals`.
- `features.rs`: one Point per (station, parameter, analysis time).
  `datetime` is OGC datetime over the analysis times (an instant that is
  none selects nothing), the latest without one; at most
  `MAX_QUERY_GRIDS` analyses (times × parameters, after a `parameter` /
  `time` pre-filter that only narrows what is read), else `QueryTooLarge`.
  Without `sortby`, only the page's features are built.
- **Features `/items` runs on a request worker with no deadline, so it must
  never block**: `residual_grids` reads through `cached_grids_for` when no
  deadline is set. Hits are served; at most `MAX_STARTS_WITHOUT_WAITING`
  (4) misses are queued (single-flight, bytes reserved, dropped unstarted
  after `REQUEST_GRACE`), and the request is `ResourceExhausted` at once
  (503 + `Retry-After: 1` in api-features). Each retry is served what is
  cached and queues the next misses. With a deadline (tests, a future EDR
  `items`) it waits until it, as maps do. `feature_count` reads
  `Inner::latest` and never computes.
- Ids are `<parameter>@<time>@<lon>,<lat>` (`~<n>` for the n-th further
  station at one position, the slice being sorted by position); positions
  are `f64` shortest decimals that parse back to the same bits.
  `tests/reference/loo_reference.py` applies `idw_adw_reference.py` to each
  slice without the station; `tests/residuals.rs` pins it to 1e-9.

## Metrics

`station_grid_stations{collection,parameter}` (the stations behind the
latest analysis — the first thing to check), `station_grid_loo_rmse` and
`station_grid_loo_residuals{collection,parameter}` (the RMSE of its
leave-one-out residuals in the parameter's units, and the stations with
one), `station_grid_analyses_total`, `station_grid_failures_total`,
`station_grid_last_analysis_ms`, the `station_grid_cache_*` family and
`station_grid_compute_*` admission; panels on the dashboard's Engines ›
Station grids tab. Keep them in step.

## Not in phase 1 (follow-up issue)

Quality flags, projected analysis grids, a per-time content version (a
`MapEngine` trait change), kriging/natural neighbour, parallel
interpolation of one large grid across the pool, provenance as structured
collection metadata (#1206).
