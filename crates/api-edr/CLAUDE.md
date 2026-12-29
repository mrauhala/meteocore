# api-edr crate — Claude Instructions

OGC API - EDR HTTP layer. Read the root `CLAUDE.md` first.

## README.md is the EDR status page — keep it current

`crates/api-edr/README.md` holds the conformance-class, query-type,
parameter and per-engine support matrices (what works, what is partial,
what is missing, and the known-gap order). **Any change to EDR behaviour
— this crate, `EdrEngine` in ds-core, an engine's `EdrEngine` impl or its
`supported_query_types` — must update that README in the same PR.** A
reviewer should be able to answer "does engine X support query type Y?"
from the README alone, without reading code.

## CoverageJSON schema compliance (critical)

All CoverageJSON output MUST validate against the OGC CoverageJSON 1.0 schema
at `schemas/coveragejson.json`. Integration tests in
`tests/covjson_validation.rs` validate against it.

**When modifying `src/response.rs` or adding new CoverageJSON output, always
run `cargo test -p api-edr`.**

Key schema rules:

- **Coverage**: requires `type` ("Coverage"), `domain`, `parameters`,
  `ranges`.
- **Domain**: requires `type` ("Domain"), `axes`, `referencing`.
  `domainType` triggers axis constraints.
- **PointSeries**: x/y single-value axes, t string-values axis, z optional
  single-value axis.
- **Grid**: x/y numeric-values axes, t and z optional. NdArray shape:
  `[t, y, x]`, `[y, x]`, `[z, y, x]`, or `[t, z, y, x]`. A collection with
  time emits only the `t`-leading forms, one step included (#1412); the
  `t`-less forms are what the schema allows for a collection without time.
- **VerticalProfile**: x/y single-value, z numeric-values axis, t optional
  single-value. NdArray shape: `[z]`.
- **Parameter**: requires `observedProperty` with `label` as an i18n object
  (`{"en": "..."}`).
- **NdArray**: requires `shape` and `axisNames` when values has >1 item;
  `values.length` must equal the product of `shape`.
- **i18n objects**: keys must be BCP 47 language tags (e.g. `"en"`).
- **Reference systems**: spatial uses `GeographicCRS` with the CRS84 id;
  temporal uses `TemporalRS` with `"Gregorian"` calendar.

### Adding a new domain type

1. Add a variant to the `DomainDescription` enum in `ds-core/src/model.rs`.
2. Add a match arm in `build_domain()` in `src/response.rs`.
3. Check the schema's `domainBase.dependencies.domainType` for axis
   requirements.
4. Add a validation test in `tests/covjson_validation.rs`.

Currently implemented: `Point`, `PointSeries`, `Grid`, `VerticalProfile`,
`Section`, `Trajectory`.

## Instances (forecast model runs, #337)

The shared machinery is `ds_core::instances` (see root CLAUDE.md). This crate
owns the instance-id string form:

- Routes: `GET /collections/{id}/instances`, `/instances/{instanceId}`,
  `/instances/{instanceId}/{position,area,radius,cube,trajectory}`
  (`handlers::INSTANCE_QUERY_TYPES`). No-instance routes default to the
  latest run. Each instance route shares its query's `run_*_query` with the
  collection route, which passes the run to the engine; the engine reads
  that run alone, never another run's step (#924: GRIB, QueryData, Zarr and
  NetCDF pin it through `select_run`, an M path included). No
  `/instances/{instanceId}/locations`: no engine with runs has named
  locations; route it only with one that does.
- Collection metadata gains an `instances` data_query, and the OpenAPI spec
  advertises the instance paths — both gated on `get_instances()` being
  non-empty.
- Unknown instance id → 404 (`select_run` returns `None`).
- `/instances` lists runs **newest first** (descending reference time,
  #1054: on an archive the latest run was on the last page).
  Engines keep answering ascending (`get_instances`,
  `instance_reference_times`, `build_instances`), and WMS `reference_time`
  (`RasterInfo.reference_times`) stays ascending; run selection
  (`select_run`, `None` ⇒ latest) picks by key and has no order. Only the `instances` handler sorts
  descending, before paging, so `offset` 0 is the latest run and `next`
  walks toward the oldest. Never reverse it in an engine or in
  `build_instances`. Pinned by `instances_tests`
  `instances_pages_run_newest_first_across_page_boundaries`.
- The id is `ds_core::instances::format_instance_id`: RFC 3339 UTC,
  `2026-06-07T06:00:00Z` (MetOcean EDR profile, #947). Links carry its
  colons unencoded (RFC 3986 `pchar`): never pass it through
  `encode_path_segment`, which encodes `:`. A link echoing a request's id
  re-emits the canonical form (`handlers::instance_path_segment`), since
  `{instanceId}` also accepts other RFC 3339 offsets and the pre-#947
  compact `20260607T0600Z` stamp.

### Long run axes (#1006)

An archive can keep thousands of runs; its instances list was once 95 MB.
`ds_core::time_axis` decides what is long (`MAX_LISTED_VALUES`, 500, shared
with WMS):

- `/instances` never builds every run of a long axis: it reads
  `EdrEngine::instance_reference_times` (keys only), pages it
  (`INSTANCES_PAGE_SIZE` 100 without `limit`, `limit` clamped to 500,
  `offset`, `page_window`, `numberMatched`/`numberReturned`, `next`/`prev`)
  and builds the page's runs with `find_instance`, newest first. Without
  `limit` a list of at most 500 runs is answered whole via `get_instances`,
  sorted newest first like a page. `params::parse_instances_query` 400s
  anything but `f`, `limit`, `offset`, and `offset` without `limit`.
- What every run's document shares is read from the engine once per request:
  `CollectionMetadata::new`, then `build(Some(run))` per run. Never call
  `build_collection_metadata` in a per-run loop.
- `parameter_names` is built from `get_parameter_descriptions()`, the
  engine's shared `Arc<ParameterDescriptions>` (#1500): a `BTreeMap`, so it
  iterates in name order and the document neither copies nor sorts it. That
  order keeps the bytes, and the ETag, the same from request to request
  (#499). Engines build it where their parameters change, and `Derived`
  only when the engine's `Arc` or its plan changes. The server test
  `cache_plan::tests::every_edr_engine_shares_its_parameter_descriptions`
  fails for an engine that builds it per call.
- Collection metadata never describes the run axis: no `extent.custom`, and
  nothing in `CollectionMetadata` reads `instance_reference_times` or
  `get_instances` (`instances_tests`' `archive-doc` mock panics on either), so a
  collection document stays O(1) in the run count. EDR makes a custom
  dimension's `id` a data-query parameter
  (`/req/edr/custom-dimension-response`), and the data queries do not take
  `reference_time`: advertising the run axis as a custom dimension waits for
  that parameter. Repeating intervals in `extent.temporal.values` fail the
  EDR 1.1 bundle, which types its items as date-times, while 1.1 is declared.
- A forecast engine overriding `get_instances` overrides
  `instance_reference_times` too, from its run map's keys; the default clones
  every run's valid times.

## Output formats, GeoJSON (#929) and CSV (#1066)

- `params::query_formats(query_type, engine.serves_station_series())` is
  the one list of formats a data query offers: the handler negotiates over
  it (`f`, else `Accept` by q-value, else the default), and
  `data_query_variables` (`output_formats`) and `api_definition()` print
  it. Never hard-code a format list elsewhere. When `Accept` chose among
  several formats the response carries `Vary: Accept`.
- EDR GeoJSON (`src/geojson.rs`) is one feature per coverage (per station),
  the series as `time` + per-parameter arrays in `properties`. It names each
  coverage by the one `get_locations()` entry at its exact coordinates: that
  is what `EdrEngine::serves_station_series` promises. An engine opting in
  must pin it with a test (`station_series_sit_at_listed_locations`).
  `/locations/{id}` names its coverages by the requested id instead, and a
  list by each coverage's own id: `query_location_list` returns the owner
  of every coverage (`GeoJsonRequest::location_ids`).
- GeoJSON rendering reads `get_locations()`, so it runs inside the query
  executor with the query, never on an HTTP worker.
- `get_locations()` is the engine's shared `Arc<LocationSnapshot>` (#1083).
  Every path borrows from it: `/locations` pages are slices
  (`response::LocationRows`), and `items`, GeoJSON and CSV naming and the
  unknown-id check of a location list look ids up with
  `LocationSnapshot::by_id`; GeoJSON and CSV name a coverage by its point
  through `LocationSnapshot::at`, an index built once per snapshot. Never
  copy the list, or build a set or index of it, per request: at 200 000
  stations a copy is about 20 MB.
- CSV (#1066, `src/csv.rs`) is offered where GeoJSON is and on a station
  collection's `area`: one long-form row per location, time and parameter,
  named through the same `StationNames` and `geojson::station_series_axes`,
  so it also renders on the executor. Numbers go through
  `serde_json::Number` (the JSON's own text); text cells keep RFC 4180
  quoting and the OWASP formula guard (a `'` before `= + - @`, tab, CR or
  `'` at a cell's start, and before those or `"` right after a `;`, so it
  undoes exactly). A row is 10 to 20 times a CoverageJSON value's bytes,
  so the body has its own cap, `csv::MAX_BYTES` (64 MiB, a 400 over it):
  one writer runs twice, into a counting sink that stops at the cap, then
  into a buffer of exactly the counted size. Keep both passes on the same
  code, and never reserve per series.
  Never offer it for a gridded result without a decided layout.

## Radius queries (#513)

`GET /collections/{id}/radius?coords=POINT(lon lat)&within=<n>&within-units=km|m|mi`
(and the `/instances/{id}/radius` twin) is the area query in disguise:
`EdrEngine::query_radius` has a default that turns the circle into a
64-vertex geodesic `POLYGON` (`ds_core::feature::radius_polygon_wkt`) and
calls `query_area`, so an engine gets radius for free by adding `"radius"`
next to `"area"` in `supported_query_types` — do both or neither. Every
gridded engine returns the circle's bbox as the `Grid` domain with the
cells outside the disc masked to null (a CoverageJSON Grid must be
rectangular); station engines test each point (#671). The
handler 404s a collection that doesn't advertise `radius` (same capability
guard as trajectory), rejects `PNG`, and `data_queries.radius.link.
variables.within_units` advertises the accepted units (`params::WITHIN_UNITS`).
The radius is capped at 1000 km (`params::MAX_WITHIN_M`); a circle
containing a pole or crossing the antimeridian is a 400 (#667). Engine
errors from every route that calls an engine, the `/locations` inventory
included, map through `map_query_error`, by `DataServerError::class()`
(#17); its one EDR-specific answer is the deadline's 504. An inventory the
engine reports `LocationNotFound` (a PVOL site not in the catalog yet) is
an empty one (`location_inventory`): a 200 empty `/locations` list, and a
404 for each id in it.

## Queries off the collection's area (#809)

A query is `LocationNotFound` (404) only when its whole geometry lies outside
the collection's area; one partly inside is a 200 with nulls outside.
`ds_core::footprint` is the one home of the decision (`require_any` for a
position, a MULTIPOINT and a trajectory's samples, `require_polygon` for an
area or radius, `require_bbox` for a cube); an engine passes its own test of a
point, the one its sampling makes, never the CRS84 bbox. Decide it before any
data read. `EdrEngine::query_positions` answers nulls for the points outside
while one is inside; an engine overriding it does the same. A station
collection (`serves_station_series`) leaves such a point out instead.
`run_position_query` queries the first `limit` points and asks for all of them
only when those are a 404 or too few coverages, so `limit` never turns a mixed
MULTIPOINT into a 404. `server/tests/edr_off_area.rs` runs the rule over every
engine with a fixture: add a new engine there. README.md "Outside the area"
holds the per-engine table and the exceptions.

## Grid longitudes across the antimeridian (#1679)

A `Grid`'s `x` ascends. CoverageJSON (21-069r2, "Axis objects") says the
values of a `primitive` axis whose reference system orders them "MUST be
ordered monotonically", and states no ±180° bound on a longitude, so an
answer across the antimeridian runs on past 180° (170…190) instead of
stepping back to −180°. `schemas/coveragejson.json` does not check it: an
engine's test must. RFC 7946 §3.1.9's cut at the antimeridian is about
GeoJSON geometries, not this axis.

- One rule for every engine: `ds_core::geo::ascending_longitudes(x, west,
  cell)`. It moves the whole axis by whole turns, within ±180° where it
  fits, else starting at the box's west edge. `QueryPolygon::grid_axes`
  applies it, so every `fit_grid` engine has it; a cube or a native window
  calls it itself. Never wrap an axis value by value.
- A lookup not periodic in longitude takes an axis value through
  `ds_core::geo::crs84_lon` (`QueryPolygon::contains`, a store window, a
  raw forward transform). `SourceGrid::position` takes any turn.
- Native columns side by side stay in the grid's own order; two runs with
  a gap only where the box leaves out the grid's middle (GRIB, station-grid
  cube). Null-filling that gap would add the rest of the world to the
  answer and its budget. README "Grid longitudes" has the client's view.
- Point, trajectory and section domains report the longitudes of the path
  asked for, within ±180°: their axes are not an ordered `x`.

## Trajectory (#926)

`EdrEngine::trajectory_shape` decides what `/trajectory` is for a
collection, and the handler, `data_queries` and `api_definition()` all read
it:

- `AlongPath` (default; GRIB, QueryData, Zarr, NetCDF): the handler parses the
  whole WKT with `ds_core::trajectory::TrajectoryPath` before dispatch and
  enforces EDR 1.2's exclusions (Z/ZM + `z`, M/ZM + `datetime` → 400);
  CoverageJSON (and HTML) only — `params::query_formats` takes the shape, so the
  handler's negotiation (`f=PNG`/`GeoJSON` → 400 before the query runs) and
  `data_queries.trajectory` `output_formats` cannot disagree; runs on the
  query runtime's workers like position. Engines build the response with
  `ds_core::trajectory::TrajectoryPlan` — never a per-engine copy of the
  parse/densify/snap/layout rules — and sample per field, chunk or window,
  never per sample.
- `CrossSection` (ODIM PVOL sites): the coords go to the engine unparsed
  (its own 2-D parser), PNG heatmaps are offered, and it runs on the
  blocking pool (`spawn_blocking_pixel_handle` needs a blocking thread). Its PNG
  is drawn there too, inside `execute_query` (`render_section_png`), never
  after the `.await` (#1498, `png_plot_tests`'
  `section_png_is_drawn_on_the_query_executor`).

The `Trajectory` domain's composite tuples must be unique (`uniqueItems`):
the plan drops a repeated node, which reads the same field at the same place.

## Unknown query parameters

Every route but `/api/docs` answers a query parameter it does not take with a
400 naming it. serde drops a name a `*QueryParams` struct lacks, so a route
with one goes through `api_common::errors::get_accepting(handler,
params::*_PARAMETERS)`, and one that reads only `f` through `format_only_get`;
`/collections`, `/locations`, `/cube`, `/items` and `/instances` check their
raw pairs. A new parameter needs the struct field, the list and the
operation in `/api`: `every_operation_takes_exactly_its_declared_parameters`
(`tests/openapi_tests.rs`) fails when the last two differ. The query form
(`query_form::bare_query_form`) answers before the handler, so it checks the
same lists. `server/tests/collection_id_links.rs` crawls the server's own
links and fails on one a route refuses.

## Cube queries (#925)

`GET /collections/{id}/cube` (and the `/instances/{id}/cube` twin) calls
`EdrEngine::query_cube` with a parsed `ds_core::feature::Bbox`, the resolved
`z` levels and a `ds_core::cube::CubeResolution`. The handler reads the raw
query pairs through `params::CubeQueryParams::from_pairs`, so an unknown or
repeated parameter is a 400 listing `params::CUBE_PARAMETERS` — keep that
list, the OpenAPI operation (`cube_operation`) and the README in step. It
404s a collection that does not advertise `cube` before validating anything,
rejects `PNG` and any `crs` but CRS84 (`params::check_crs`), requires `bbox`
(four numbers, or six whose vertical pair is a `z` interval an explicit `z`
overrides), and maps `resolution-*=0` to `None` (native). On a
collection without a vertical axis `z` and a six-number bbox's vertical pair
are ignored (EDR 1.2 `/req/edr/z-response` A, via `resolve_z_selector`) but
`resolution-z` is a 400. A `datetime` list goes through `datetime_list::run`
like the other data queries: each instant's `[t, z, y, x]` grid shares x, y
and z, so the merge joins them along `t`. `data_queries.cube.link.variables.height_units` (required by EDR 1.2)
is the vertical axis unit. The OpenAPI parameters are the EDR 1.2
`cube-bbox`, `cube-z`, `resolution-x/-y/-z` and `crs` components, copied
verbatim (`crs` adds its requirement's `style`/`explode`, says it accepts
CRS84 only and gives CRS84 as its example instead of `native`).
`ds_core::cube` holds the shared pieces engines use: `axis_positions`
(both ends included), `nearest_indices` (half-cell tolerance, a position off
the grid is missing) and `check_cube_budget` (`MAX_AREA_VALUES` across
timesteps × levels × cells × parameters).

## Items (#928)

`GET /collections/{id}/items[/{itemId}]` (`src/items.rs`) delegates to the
collection's `FeatureEngine`; there is no `EdrEngine` method for it. The
server fills `EdrState::feature_engines` in `admin.rs`
(`EngineHandle::edr_items_engine`) for every EDR collection whose engine
implements both traits over the same collection (CSV, BUFR, PostGIS stations,
nowcast) — `edr` in `apis` enables it, `features` is not required. Only those
collections get `data_queries.items`, the `/api` paths and a non-404 route,
and never under an instance.

- Reuse, do not re-implement: bbox/datetime parsing, the GeoJSON encoding and
  the paging links come from `api-features` (`params`, `response`) — the one
  API-to-API dependency. A Features change to them changes EDR items too.
- EDR's own parts: `limit` per `/req/edr/rc-limit-*` (default 10, max 10 000
  clamped, anything but a positive integer 400), links under `/edr`, GeoJSON
  only, execution on the EDR executor, ETag over the page with `timeStamp`
  blanked.
- Only `bbox`, `datetime`, `limit`, `offset`, `f` (item: `f`); anything else,
  or a repeat, is a 400 naming them. Adding a Features extension (`sortby`,
  property filters, `crs`) means validating it here and documenting it in
  `openapi_parameters`.
- No `itemType` or `rel=items` link on the collection: the workbench and
  Features clients read those as a Features resource with an HTML view.
- The body is EDR GeoJSON (`/req/edr-geojson/content` A, #970): `EdrMembers`
  adds `datetime`, `parameter-name`, `label` and `edrqueryendpoint` to every
  feature's properties, after the Features encoding and only here, never in
  the Features API's `/items`. A station item is one of the collection's
  locations and gets what its `/locations` feature says, from the same
  sources (`get_locations`, `get_parameters`, `get_temporal_extent`), so the
  two cannot disagree; `crates/server/tests/edr_geojson.rs` pins that on CSV
  and BUFR and follows the endpoint. Location ids in links go through
  `geojson::encode_path_segment`, on `/locations` too. An item that is no
  location (a nowcast cell) names the radius query its engine sizes in
  `EdrEngine::item_radius`, else a position query, else the collection;
  the nowcast case is followed end to end in the same test file.

## Misc

- **`data_queries` link variables (#918).** `data_query_variables` in
  `src/handlers.rs` is the one table of what each query type advertises:
  `title`, `description`, `output_formats`, `default_output_format` and
  `crs_details` (`params::{DATA_QUERY_CRS, CRS84_WKT}`), all required by
  EDR 1.2. A query type without an arm there is not advertised at all, so a
  new query type needs one. Trajectory's arm depends on the engine's
  `TrajectoryShape` (formats and description). When `crs` lands (#84), its CRSs join
  `crs_details`; keep the WKT longitude-first (`crs84_wkt_is_longitude_first`).
- Area answers fitted to the value budget (`QueryPolygon::fit_grid`,
  #1436) carry `DomainDescription::Grid.coarsened` when coarser than native;
  the JSON emits it as the `meteocore:resolution` domain member
  (`response::RESOLUTION_MEMBER`, `{native, served}` `[dx, dy]` degrees),
  absent at native resolution. A `datetime` list shares the budget among
  its instants (`AreaShare::answers`, entered in each instant's job of
  `answer_instants`: the scope is a thread-local, and an instant runs on
  another thread than the list), and the derived
  wrapper reserves its added ranges (`AreaShare::extra_parameters`):
  without either, a grid filling the budget alone turns into the list's or
  wrapper's 400. `data_queries.area`/`.radius` describe it when the
  engine's `coarsens_areas()` is true.
- Cross-section responses (`query_trajectory`, ODIM PVOL) are CoverageJSON
  `Section` with a composite `[t,x,y]` axis + numeric `z` axis. When the
  domain carries `coverage_floor` (#514), the JSON emits it as the
  `meteocore:beamCoverage` **foreign member** on the domain (raw metres,
  one per node) — NOT an axis (the schema forbids extra axes) and NOT a
  parameter (naive clients would plot it as data); the `f=png` heatmap
  draws it as a hatched-below "lowest beam" overlay line. The PNG stacks one
  panel per parameter; size it with `params::section_plot_dimensions`
  (default height grows with the panels, a misfit is a 400 naming
  `parameter-name`), never let `render_heatmap` fail it as a 500. Each panel draws with its own parameter's style (#1159):
  `plot_convert::section_response_to_heatmaps` resolves
  `ds_render::resolve_layer_style(styles, id, Some(parameter), None, "default")`
  per panel, the `{collection}/{parameter}` layer WMS, Maps and Tiles draw
  it with, else the collection's, and `ds_render::Heatmap` carries that
  colormap. Never colour every panel with the collection's `default`.
- A time series of vertical profiles is a time-height section in `f=png`
  (#1568): `plot_convert::time_height_sections` answers `None` for every
  other result, which `coverage_response_to_panels` then draws as before.
  `MAX_OVERLAID_TIMES` (6) is the most times drawn as lines. The y axis
  points as `VerticalKind::direction` says, never by a name or unit. Each
  `TimeHeightColumn` keeps its profile's own levels; never resample them to
  a common axis. Colours go through `panel_colours`, shared with the
  cross-section. A section that does not fit the `height` falls back to the
  lines, not to the cross-section's 400: those requests were always
  answered.
- Size a line chart with `params::chart_plot_dimensions`, never a fixed
  default: a panel under `ds_render::CHART_MIN_PANEL_PX` draws nothing, and
  ten parameters in 600 px were a blank image. It grows from four parameters as
  the cross-section does (`grown_height`), and a misfit is the
  cross-section's 400. Its font is `glyph` in ds-render's `plot.rs`: a
  character it lacks is a hollow box, so a new unit or title character gets
  a glyph there. The HTML data page embeds its chart only when the same function says
  it fits, by `plot_convert::panel_count`.
- `f=png` time-series plots are why this crate (alone among API crates)
  depends on ds-render.
- A location with no data in the requested window returns `LocationNotFound`
  → 404 (an empty PointSeries would fail schema validation). In a list of
  ids it contributes nothing instead; see "Location lists" below.
- When adding endpoints or params, update `api_definition()` in
  `src/handlers.rs` (OpenAPI).
- **`/api` lists every status a route answers (#965,
  `/req/oas/completeness`).** Build an operation's `responses` with
  `responses(ok, METADATA_ERRORS | QUERY_ERRORS)`;
  `document_router_responses` adds 304 (`conditional_get`) and 500 to every
  operation. A status a route newly answers joins `SHARED_RESPONSES` and the
  operation's list: `tests/openapi_tests.rs` sends requests and fails on an
  answered status the operation does not document. Every data query reads
  and declares `crs` (`request_crs`, CRS84 only, #84) and `f`, whose `enum`
  only `data_format_parameter` builds. `/api` is sent as
  `application/vnd.oai.openapi+json;version=3.0`.
- **Per-parameter time axes (#819).** When
  `EdrEngine::get_parameter_available_times(name)` is `Some`, that
  parameter's `parameter_names` entry carries its own `extent.temporal`
  (EDR 1.1's parameter schema allows an `extent`); the collection extent
  stays the union. Instances keep the run's axis. Built by
  `temporal_extent_json`, the same builder as the collection extent;
  `per_parameter_temporal_extent_validates` pins it against the schema.

## `z` and `datetime` grammar (EDR 1.2, #921)

- `z` is parsed by `params::parse_z` (level, list, closed and open
  intervals, recurring `Rn/min/step` → a list) and resolved by the
  handlers' `resolve_request_z`: a collection with no vertical extent
  **ignores** a well-formed `z` (`/req/edr/z-response` A, a SHALL); a
  malformed one is a 400. Do not reintroduce the old 400 — WMS/Maps/Tiles
  `ELEVATION`/`elevation` keep theirs, EDR does not.
- A `z` list, and the levels `Rn/min/step` expands to, reach the engine in
  the order `get_vertical_extent().levels` runs, each once
  (`resolve_z_levels` through `ds_core::vertical::in_axis_order`, #1434):
  CoverageJSON 1.0 §9.6.1.1 makes an axis's values monotonic, and a listed
  subset then reads like the answer without `z`. Engines that match a list
  against their own levels (GRIB `selected_levels`, NetCDF `query_levels`,
  ODIM `snap_levels`) order it with the same helper, so a direct call
  answers the same. Each keeps its own direction: bottom first on GRIB and
  NetCDF, lowest sweep first on ODIM PVOL.
- A `datetime` list `T1,T2,T3` (`params::parse_datetime`) is one engine
  query per instant `(t, t)`, merged by `src/datetime_list.rs`. Every data
  query handler calls the engine through `datetime_list::run`; a new one
  must too, rather than converting the selector to one engine window itself.
  The list skips an instant only on `LocationNotFound`, so an engine must
  report "no step/row in the window" as that (404), never `InvalidParameter`,
  which fails the whole list (#968). Gridded areas join along `t` because
  every engine puts the steps it served on a `t` axis, one included
  (#1412); the merge never adds one. A `Grid` without `t` comes only from
  a collection without time and is never given the listed instants as
  steps it does not hold. A coverage without a `t` axis to merge along is
  dropped only when it is identical to another instant's, range values
  included; one whose values differ stays, in a `CoverageCollection`.
- `area` and `radius` call `datetime_list::run_stations`: on a station
  collection the merge never joins coverages at a place several stations
  share. A `QueryResult` carries no station id, and an instant leaves out a
  station without data, so nothing tells whose coverage it is. Shared means
  several `get_locations()` entries there (`LocationSnapshot::is_shared`) or
  several coverages there in one instant's response; both are needed, for
  stations that never report at the same instant and for stations the
  inventory does not list. Never key this on position within a response.
  `position` and a location id answer one station per point or id, so they
  keep `run`.
- A list's instants run side by side (#1522): `answer_instants` hands them
  to `ds_executor::field_jobs::run_field_jobs`, at most
  `INSTANT_CONCURRENCY` (4) at once, each past the first only in a query
  slot free at the start and never the last free one
  (`QueryBudget::spare_slots` takes two and gives one back, never waiting,
  so a queued query is never overtaken and the next query always finds a
  slot; at `query_workers()` = 2 every list runs in turn). A list therefore
  runs no more engine queries at once than EDR admits, and each engine's
  per-query bounds (GRIB's field memory, an ODIM composite query's
  unbudgeted read, NetCDF's plan caps) hold per slot, as for separate
  requests; never raise the bound without that. The engines' own field jobs nest inside an
  instant's job: both `block_in_place`, so no worker parks (#1200,
  `instants_running_field_jobs_complete_on_a_small_runtime`). The query
  closure is `Fn + Send + Sync + 'static`: it owns what it reads (clone
  the engine `Arc`, the coordinates), and per-instant state is its own,
  never shared across instants (position counts each instant's values
  itself; `run_within` holds their sum to `POSITION_BUDGET`, whose 400 a
  list has always answered; so up to 4 instants may each hold up to 1 M
  values before it refuses, one slot each). Answers arrive in any order;
  one that decides the list (an error other than `LocationNotFound`, or
  values past the budget) starts no more instants, and the running ones
  finish, so a deciding error waits for them. The outcome is then replayed
  in instant order, by the rules of one instant after another, so the
  body, ETag and error never depend on timing: the first instant's error,
  or the budget's 400 at the instant passing it; an instant without an
  answer means the deadline passed (504). The scheduler's own
  `DeadlineExceeded` falls through to that replay, but no client sees the
  difference: the executor's `timeout_at` answers a query still running at
  its deadline with the 504 first. So a deciding error waits for its
  running siblings, and the list is a 504 if one runs past the deadline.
  Instants side by side compete for the engines' process-wide fail-fast
  byte budgets (`pvol_read`, `netcdf_read`, …): a `ResourceExhausted`
  while others ran is no answer, starts no more instants beside it, and
  once the running ones finish, the instants without an answer run one at
  a time in order until one decides the list. GeoTIFF, ODIM and NetCDF
  also report a store read that failed after its retries as
  `ResourceExhausted`, so a refused instant is asked again only when the
  time left before the deadline covers the time its refusal took; else its
  refusal is the answer (`a_refusal_without_time_for_another_attempt_is_the_answer`).
  Pinned by `answers_are_those_of_one_instant_after_another`,
  `the_first_instant_in_turn_decides_the_error`,
  `a_deciding_error_outlives_the_deadline_of_a_running_sibling`,
  `instants_refused_beside_others_are_asked_again_in_turn`,
  `spare_slots_never_overtake_a_waiting_query`, and against a remote
  GeoTIFF store that delays each read by the server's
  `edr_datetime_list_reads`.
- A repeating interval `Rn/date-time/duration` (#933) expands inside
  `parse_datetime` to the same `DatetimeSelector::Instants`, so handlers
  never see it. `n` counts instants, like `z`'s `Rn` (the informative
  annex's "repetitions" reading is the outlier); the duration goes through
  `ds_core::datetime::parse_iso8601_duration`, which rejects years and
  months and must stay overflow-safe, since request input reaches it.
- An interval that ends before it starts is a 400 in `parse_datetime`, on
  every route (#932), as in Features, Maps and Tiles. Before, it reached the
  engines: CSV and BUFR `BTreeMap::range` panic on a reversed range.

## Caching headers (#499)

Every 200 carries `Cache-Control` + a weak content-derived ETag,
`W/"<16 hex>"`, and a matching `If-None-Match` short-circuits to 304 —
added by the `caching::conditional_get` middleware wrapping the whole
router (`api_common::caching`, shared with Features and the shared root;
the pure pieces are `ds_core::http_cache`). Policy:

- The tag is weak because the server's `CompressionLayer` gzips the body
  outside this router, after it was tagged: the plain and the gzipped
  responses carry one tag, which a strong tag must not (#1500). Build
  every tag with `api_common::caching::etag`, never `etag_of`.
  `If-None-Match` compares weakly (`ds_core::http_cache::if_none_match_matches`,
  RFC 9110 §13.1.2), so `W/"x"` and `"x"` match each other, over every
  line of the field (`api_common::caching::if_none_match`).
- A 304 keeps the 200's `Vary` and adds the `accept-encoding` the
  compression layer gives a 200 it compresses but never an empty 304
  (`compressed_by_server`, RFC 9110 §15.4.5). It states no
  `Content-Length`: axum puts `0` in the header map, hyper sends none
  without a body (the server's `middleware` tests check the wire).
- Default (metadata, "latest"/open-ended queries): `public, max-age=60`.
- *Settled* data queries — closed `datetime` interval whose end is ≥1 h in
  the past — get `public, max-age=86400` via `with_data_cache_control` in the
  data-query handlers. Never `immutable`: observations back-fill and rolling
  retention prunes, so the response can still change; expiry + ETag
  revalidation bounds the staleness to a day.
- Except where a run can still change the answer, on a collection with
  runs (`handlers::Runs`, #1500). A run is published before all its steps
  are in (GRIB, NetCDF leads appended to a published run), and a later run
  covers valid times from its reference time on. With `newest` the newest
  run's reference time (`EdrEngine::latest_reference_time`, O(1)): an
  `/instances/{id}/…` route of the newest run is never settled, nor a
  no-instance route whose window is open or ends at or after `newest`.
  Every other answer keeps its window's policy: an older run's, and a
  no-instance window ending before `newest`, which no later run reaches.
  `items` keeps the window's policy: it reads no run (a nowcast's cells
  are fixed once a generation is taken).
- A 304 still recomputes the query (no content cache at this layer — EDR
  query keys barely repeat, #202); it saves the transfer, and `max-age`
  saves the request.

Every data query's 200 is built by `handlers::data_response`, which hashes
the body on the executor, inside `execute_query` and the query's slot, and
sets the `ETag`; the middleware honours a tag it finds and passes that body
through untouched (#1500). Hashing it there instead, on the request runtime
after the slot is released, cost about 12 ms for a 9 MB area body. A new
data-query format builds its response with `data_response` too;
`caching_tests`' `data_queries_tag_their_own_bodies` serves position, area,
radius, cube, trajectory, a location and a location list, and an instance
route, in each of position's formats, without the middleware and fails on
a 200 without its own tag. `items` and `/locations` also set theirs on the
executor. `items/{itemId}` (one feature, from memory) is hashed by the
middleware.

A new metadata handler needs no caching code unless its 200 body embeds a
per-request value (a generation timestamp, a random id): a body-hash ETag
then never matches, so precompute the ETag over the body with that field
blanked and set the `ETag` header yourself — the middleware honours it (see
`items` and the Features `items` handler).

## Query execution and limits (#178, #585)

Every data query uses `executor`: normal engines run as tasks on ds-executor's
shared query runtime, `ds_executor::query_runtime()` (storage sync bridges are
valid there), cross-section trajectories on its blocking pool for their
explicit-handle I/O. WMS GetFeatureInfo runs on the same runtime (#1103):
never build a runtime of this crate's own again. The admission and the
30-second `QUERY_TIMEOUT` stay this crate's, apart from GetFeatureInfo's
render slots and deadline: `ds_executor::query_workers()` queries run at once
(2–8, one per runtime worker). Never call synchronous engines directly on
HTTP workers. The admission queue is bounded to 32 waiting requests; deadlines include queue
time and any wait for a runtime worker, which GetFeatureInfo queries share. Beyond the queue, admission fails fast. Permits live with the
work, including after client timeout/disconnect. Check `QueryBudget::expired`
between MULTIPOINT elements and between listed location ids. Validate the whole coordinate list before dispatch;
keep point, byte and combined-value limits and OpenAPI/README documentation aligned.

Position handlers delegate the validated POINT list to `EdrEngine::query_positions`.
The default queries sequentially; engines may share field reads across points.
The response callback enforces the combined value limit and cancellation before
accepting each point. Batch implementations must also check their full allocation
budget before fetching. The executor installs `ds_core::deadline` for storage
and engine loops; propagate it explicitly to field workers and map expiry to 504.

Response bodies (#1041) go through `response_budget`: one process-wide
`ds_executor::budget::ByteBudget`, `[memory.caches] edr_response` (512 MiB),
for every body a data query or `/locations` encodes. Render every body on
the executor, inside `execute_query`, never after its `.await`.
CoverageJSON (`response::CoverageJson`) and EDR GeoJSON are serialised
through `response_budget::Writer`, which reserves each buffer before
allocating it and stops at the query deadline; CoverageJSON range values
are written straight from the result, never through a `Value` tree. CSV
reserves its counted size before it allocates (`csv::write_station_series`'
`admit`). An HTML data page (`html::coverage_page`) is admitted once,
before anything is built. A first pass serialises the CoverageJSON
into `response::DocumentScan`, which keeps nothing: the body's length and
the `DocumentBound` of parsing it. The page is estimated from the result
(`html::result_estimate`, each coverage's domain built alone), the same
`Estimate` arithmetic as the document's, pinned equal by
`the_page_estimate_of_a_result_is_its_documents`. The document and,
beside it, the larger of the body with the parse's transient part and
the page are reserved in ONE reservation (`response_budget::reserve_toward`).
Over the whole budget, no retry can admit the page: `Failure::Oversize`,
a 400 naming `f=CoverageJSON`, not counted among rejected admissions, so
it never feeds the shed-requests alert. Over what is free now, the 503
`ServerBusy`. Either way nothing is built. The reservation is then handed
over part by part (`Reservation::split`, over `BytePermit::split`): the
page's part to its buffer, what the body and the transient part held
released after the parse, the document's part at the end. The page's
buffer is shrunk to its length as it is handed over
(`Reservation::into_bytes`), after the document is dropped, and the rest
of its estimate is released then: an events page is about 2.3× under its
estimate (#1500, `a_held_page_keeps_its_length_not_its_estimate`). Shrink
before releasing, or the budget under-counts what stays allocated. Never reserve
more mid-way: two pages that each reserved only their document would
build both documents and then starve each other of the page, both 503
after the work (`html_admission_tests`'
`two_pages_at_once_that_fit_only_one_at_a_time_never_both_build`). The bound models how serde_json builds
a `Value`, never a size per byte: an array's `Vec` from four slots by
doubling, plus the half-size buffer its last growth moves from; with
`preserve_order` an index map's entries at its hash table's capacity, else
a B-tree's leaf or nodes; strings at their text, and a scratch buffer for
escapes. It is a bound for the CoverageJSON this crate writes, not for any
JSON: a document `serde_json` grows otherwise, or one with duplicate keys,
may take more. It carries a margin of an eighth for allocator size
classes and growth drift between a dependency bump and CI.
`html_admission_tests` pins it against the heap a parse takes with and
without `preserve_order`, and keeps it within a quarter of a full grid's
peak; keep it there when serde_json, indexmap or hashbrown change how they
grow.
`/locations` adds its own per-body cap
(`Writer::locations`, `MC_EDR_LOCATIONS_MAX_BYTES`, 16 MiB);
`MC_EDR_LOCATIONS_MEMORY_MB` is retired, ignored with a startup WARN. The
reservation lives in the body's `Bytes` owner, so it is released only when
the last clone drops: the body delivered, or the client gone. Nothing
waits: a body that does not fit is 503 `ServerBusy` with `Retry-After: 1`
(`api_common::JsonError` adds it to every `ServerBusy`), an expired query
504. A `Writer` body whose next buffer, beside the one it grows from,
passes the whole budget can never fit, nor can a CSV body past it
(`reserve_body`): `Failure::BodyOversize`, a 400 asking for less, not
counted among rejected admissions (#1500); `/locations` answers it as its
own cap, the 503 `ResponseLimit`. The HTML page lays out the `CoverageJson` body parsed back, as
`coverage_response_to_json` (`to_value`) does for tests, so the HTML page
and the JSON cannot drift: change member order in `CoverageJson`
only, where it is the order the `Value` builder it replaced wrote, byte for
byte under the server build's serde_json `preserve_order`. Not counted:
PNG plots, metadata and the engine result. `items` builds its features as
`Value`s, so it reserves what they and their text hold first, from
api-features' `Footprint` (#1610), and writes the page once with
`api_features::response_budget::encode`. `/metrics` exports `edr_response_{reserved,capacity}_bytes` and
`edr_response_rejected_total`. Pinned by `response_budget::tests`,
`coverage_tests::the_body_streams_in_the_document_order` and
`performance_tests`' `large_bodies_over_the_whole_response_budget_are_400` and
`a_disconnected_client_releases_its_response_bytes`, and
`html_admission_tests`' page tests (a full grid's page on a small host's budget,
a page over the whole budget a 400, one over a busy budget a 503).

An answer of one `Point` coverage per item (an events collection's area,
one per event) is bounded by coverages, not values:
`ds_core::feature::MAX_AREA_POINT_COVERAGES`, 100 000, sized for a
lightning client's whole-box windows, which a 400 leaves with nothing to
draw. That many write about five grid answers at `MAX_AREA_VALUES` as
CoverageJSON (`html_admission_tests`'
`point_coverages_at_their_limit_write_about_five_full_grid_answers`); the
query admission bounds how many are built at once, and an HTML page of a
large answer is admitted, or refused, by the response budget before its
document is built. The value budgets do not bound it, since a coverage may
hold one value. A new engine answering a coverage per item applies it at
its source, as engine-postgis does in its statement's `LIMIT`. A station
collection's area (PostGIS stations, BUFR: a `PointSeries` per station) is
bounded the same way, by the stations the polygon matches, data or not,
through `ds_core::feature::check_area_station_count` before any
observation is read (#1501); engine-postgis's prefilters read one station
past the cap.

Range values (#1341) are written at `NdArray::precision` through
`ds_core::model::RangeValue`: `F32` with `serialize_f32` (a value `f32`
cannot hold keeps its `f64` form), `F64` exactly as before. EDR GeoJSON
shares `response::Values`, CSV writes serde_json's text of the same
`RangeValue`, and WMS GetFeatureInfo serialises it too, so every body
answers a point with the same number; never write range values through
`serde_json::to_value` or `json!`, which keep an `f32` widened. `to_value`
parses the serialised body back for the same reason. A `datetime` list's
merged range keeps the finer precision of its steps; derived ranges take
the coarsest of their inputs (ds-core `derive`).

## `limit` and locations paging (EDR 1.2, #922)

`params::parse_limit` is the one parser: 1…`MAX_LIMIT` (10000), larger values
clamp, anything else is a 400, absent means no limit. Every data-query handler
that returns CoverageJSON passes its result through `limit_coverages` (top-level
coverages only); position also truncates the point list before dispatch, which
is safe because an answered point always yields at least one coverage. A new
data-query route must do the same and list `#/components/parameters/limit` in
`api_definition()`, trajectory and cube included: EDR 1.2
`/req/edr/rc-core-query-parameters` L allows `limit` on every data query and
has a format that cannot page ignore it (#983), so a valid `limit` is never a
400. A single coverage passes `limit_coverages` unchanged; the cross-section
PNG skips it (it plots the newest section). A malformed `limit` is still a 400
everywhere, as a malformed `z` is. `/locations` without `limit` or a filter must stay byte-identical to
the unpaged inventory (clients and ETags rely on it); with `limit` it pages
through `ds_core::collection_search::page_window`, the `/collections`
arithmetic, under the same `response_budget::Writer::locations`. That rule is the
GeoJSON's: the HTML page pages `handlers::LOCATIONS_HTML_PAGE` (100) by
default (#1138), and its row links carry `location_view_datetime`, never
the collection's last day on a station series (a station that stopped
reporting 404s there).

HTML data queries (#1138): `query_form::DATA_QUERIES` is the one list of
coordinate-placed queries and their placing parameter (`coords`, a cube's
`bbox`), read by `bare_query_form` (an HTML request without it is a 200
form, JSON keeps the 400), `error_pages::error_detail` and the breadcrumbs,
all from the matched route (`routed_query`), never the URL's last segment.
A new data query route ends in its query name and is added to that list.
Every field a form submits without JavaScript must parse: a blank `z`,
`parameter-name` or `datetime` is absent (`parse_z`,
`parse_parameter_names`, `parse_datetime`; `items` through Features'
`parse_datetime_param`, #1500), so parse any new form field through a
helper that treats blank as absent.

`params::parse_locations_query` is the one `/locations` parser (#932).
`bbox` (`parse_cube_bbox`, heights dropped), then `datetime`, filter the
`get_locations()` snapshot before paging, so `numberMatched` and the
links count the filtered list; an unpaged filtered list gets a `self` link
carrying its query. `datetime` is the engine's answer:
`EdrEngine::location_time_filter` takes `DatetimeSelector::intervals()` (open
ends unbounded, a list as one instant interval each) and returns a predicate,
built on the executor after `get_locations` (it may hold a read guard) and
called per location. Its rule is the Features one (#682): at least one
observation in an interval, from the same engine code as `/items`, so the
two list the same stations (CSV `has_rows_in`, BUFR `has_report_in`, ODIM
PVOL site views the network's `any_time_in_interval` over volume times).
The default `None` (PostGIS stations, every gridded engine) is a 400 naming
the collection, never the unfiltered list. A new station engine implements
it from in-memory indexes, never storage or SQL per request.

## Location lists (EDR 1.2, #923)

`/locations/{locationId}` takes a comma-delimited list
(`params::split_location_ids`), split on the raw path segment from the `Uri`
extractor: a literal comma separates, `%2C` belongs to an id. Never split the
decoded `Path` value, which cannot tell them apart. One id, a repeat-only list
included, keeps the single-id path byte for byte. A list goes through
`query_location_list`: one engine `query_location` per id in request order,
flattened into one CoverageCollection (or, on a station collection, one EDR
GeoJSON FeatureCollection, never PNG), capped at
`MAX_LOCATION_IDS` ids and `MAX_LOCATION_VALUES` values. A `datetime` list
runs per id through `datetime_list::run`, and ids × instants is capped at
`MAX_LOCATION_LOOKUPS` before any engine call. Engines return
`LocationNotFound` for unknown ids and no-data ids alike, so the handler
consults `get_locations()`, lazily and once, to answer 404 for an unknown id
and 204 when every id is known and none has data. The fan-out is
engine-independent, which is why `data_query_variables` advertises
`multiple_locations: true` for every collection that serves locations.

## Shared Common discovery (#739)

Use `api-common` for `/collections` validation, responses, links, Common metadata
fields, OpenAPI operation definitions and Common conformance declarations. The
adapter supplies engine extents; search and advertised metadata must agree.
See `crates/api-common/CLAUDE.md` and update `docs/ogc-api-common-matrix.md` when
changing this behavior. Do not restore the Part 4 class without implementing
and checking the recorded draft's remaining requirements.
