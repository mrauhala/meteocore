# api-common — shared Common HTTP layer

Read the root CLAUDE.md. This crate may depend on Axum/serde_json and ds-core,
but not engines or the concrete API crates. Keep framework-free policy in ds-core.

- Collection control names and validation are based on `CollectionParameter`
  and `SearchQueryParams::from_pairs`; do not add a second name allowlist here.
- `collection_operation` generates the discovery OpenAPI operation for all four
  APIs. Keep schemas, defaults, validation and response representations aligned.
- Text search follows recorded draft 25-046 §7.6–7.7: comma OR, local required/
  excluded query terms; phrases never span fields or keyword entries. q and query
  combine with AND. Keep operator encoding (`%2B`) intact through navigation.
  See README.md for explicit tokenizer and malformed-input choices.
- Apply filters, then `sortby`, before paging. Navigation preserves supported
  filters and the negotiated format, including requests that used Accept without
  an explicit f. JSON and HTML default differently (id and 1,000; title and 24,
  #1141), so an alternate link must spell out `limit` and `sortby`
  (`SearchQueryParams::explicit_page`) to name the same page.
- Adapters supply metadata and extents from their registry snapshot. Time bounds
  and advertised collection metadata must agree. Preserve EDR's distinct extent
  representation. Do not infer a sampling grid from feature interval endpoints.
- `negotiate` (`f`, else `Accept`), `with_vary` and `bad_request_msg` at the
  crate root are the one copy of the JSON-or-HTML negotiation glue (#306): an API
  maps the `NegotiationError` to its own error type and adds no copy. EDR's
  data formats have a negotiation of their own.
- `caching::conditional_get` is the one conditional-GET middleware (EDR,
  Features, the shared root's metadata). Its ETag is weak, `caching::etag`
  (`W/` + FNV-1a): the server's `CompressionLayer` gzips outside the router,
  so one tag names the plain and the gzipped body (#1500). A handler that
  sets its own tag uses `caching::etag` too; the middleware then leaves the
  body alone. `If-None-Match` is compared weakly
  (`ds_core::http_cache::if_none_match_matches`), here and in every API,
  over every line of the field: `caching::if_none_match` (or
  `if_none_match_list` to compare later), never `headers.get`. Every 304
  repeats its 200's `Vary` (RFC 9110 §15.4.5): the compression layer adds
  `accept-encoding` to a 200 it compresses but never to an empty 304, so a
  304 whose 200 `compressed_by_server` (tower-http's default predicate:
  32 bytes or more, not an image but SVG, not gRPC or an event stream)
  gets it from `vary_as_compressed`. A 304 states no `Content-Length`:
  hyper sends none without a body.
- Never hard-code an API path such as `/maps/…` in a Maps/Tiles/Features link, OpenAPI key
  or HTML URL: build it from `Mount::root(base)` (the `Mount` extension added by
  `router_at`). Cross-API links use `mounts::*`. Pass the workbench a `Surface`;
  gate its data panels on advertised links, not on the API kind (#789).
- Shared OGC API root (`shared.rs`, #789): blocks contribute routes, conformance,
  OpenAPI fragments and per-collection `Contribution`s; the composer owns `/`,
  `/api`, `/conformance`, `/collections`, `/collections/{id}`. Merge rules: links
  concatenate in block order, the first block to describe a field wins unless an
  earlier block `claims` it (raster blocks claim `storageCrs`; a native CRS without one is described only by the extent's `meteocore:nativeGrid` member, #1237), `styles` merge by
  id, `crs` lists union in block order (Features Part 2: a feature collection's
  list must be exactly what `/items` accepts, #685). Block order (Maps, Tiles, Features in `server/src/main.rs`) is therefore
  field precedence; discovery bounds follow the kept extent. Blocks must keep
  overlapping OpenAPI components identical — or namespace them, as Features
  does — and operation ids unique (tested); one route per path across blocks
  (the legend belongs to Maps: `MapsBlock::with_style_fallback` answers it
  for a raster collection only Tiles draws from Tiles' registry, and Tiles'
  shared-layout styles link it, #792). Tag every block router with its API kind
  (`tag_api_kind`). The per-API Maps/Tiles/Features services stay routed but
  are not advertised: not in the landing links (`related_services()` in
  `server/src/main.rs`) nor the workbench switcher (`SUPERSEDED`).
- Shared metadata owns keywords, attribution, license and representation links. API-specific
  fields may override id/title for instances; do not override shared links.
- Conformance declarations are deliberate. Part 4 searchable-collections is absent
  until all mandatory requirements of the recorded draft are implemented/tested.
  A class that holds only in the shared layout goes in the block's
  `shared_conformance`, never in its per-API list: Maps "Map Tilesets" needs
  `{map}/tiles`, which only the shared root has (Tiles declares it there, #946).
  `common_discovery` pins each declaration against the links and OpenAPI
  parameters it requires. Maps Background is declared on both surfaces, so
  Map Tilesets makes the shared root's map tiles take its four parameters
  too (`api_common::background_parameters`, one component per name).
  Tiles DateTime covers map and vector tiles; both
  parse time through `subset`, and vector tiles hand it to the engine as
  `FeatureQuery::datetime`.
- `workbench/map.js` prints a property number by the rule of
  `metadata::number_text` (#1140); change both together. Its tests run the
  shipped script on a stub DOM and MapLibre over `tests/fixtures/map-panel.html`,
  the panel as `map_html` renders it: `node --test crates/api-common/tests/map.test.cjs`
  (CI). After a deliberate markup change regenerate the fixture with
  `UPDATE_MAP_FIXTURE=1 cargo test -p api-common map_panel_fixture`. It also
  keeps the map's view as a CRS84 box in the map element's `data-view`,
  which the items builder's "Use map view" reads (#1143).
- The collection map (#1220): every request reads one drawn-state object that
  the controls and the time bar write (`apply`, `goTo`); never read a control
  in a render path. Only `stageFrame` adds data layers: a new raster source at
  opacity 0 with zero `raster-opacity-transition` and `raster-fade-duration`.
  `swapTo` shows a loaded frame in one paint; the old stays hidden in the pool
  while it is one of the frames ahead, else it is removed after that paint.
  Never remove or `setTiles` the visible source. A 404 tile fires no MapLibre `error`: no tile
  loaded and none failed means no data. The controls form is a no-JS GET to the
  Maps endpoint whose only named fields are Maps parameters (api-maps
  `workbench_form` submits it); script-only controls, the time bar and the WMS mode
  stay unnamed or outside it. The fragment is the map's only when empty, `#overview` or its own keys;
  never overwrite `#metadata`.
- The time bar (#1220): `mapRequest.axis` is `{start, step, count}` (step in
  seconds) or `{times}`, never an option per step; a parameter's own axis is
  on its `parameter_names` entry. Every frame names its time from the axis.
  Nothing is buffered until the viewer uses the bar; a frame not yet asked for
  goes before prefetch; tiles stage one prefetch frame at a time, images fetch
  at most two. The status line announces steps, pauses and errors, never a
  played frame; the slider moves only on a viewer's move or a pause. No
  autoplay. WMS mode comes from `shared::CollectionServices` (#1228), as do the
  page's EDR, WMS and 3D Tiles chips and guide entries: the server's per-load
  snapshot of its registries (`admin::served_by`), read in O(1); `apis`
  (`wms_endpoint`) only without it. No collection document names them, and
  `apis` over-claims (a PVOL network inventory is Features only).
- The request guide (#1228) builds examples from the document and services
  only. EDR examples follow EDR's query types (`locations` → stations,
  `position` → grid, else areas with no `datetime`): never offer a query EDR
  would 404. Escape every value; Copy is `data-copy` (app.js).
- The Extent box and the request guide read the standard `grid` in the
  `storageCrs`'s units: degrees only for CRS84 or no `storageCrs`. A grid
  with no registered CRS is read from `meteocore:nativeGrid` (#1237).
- The Overview's "Filter by" / "Sort by" chips (`ItemsOverview`, carried by
  `Contribution::items`, rendered by `collection_page`) open the items
  builder through the URL fragment (`#filter=<name>`, `#sort=<name>`), never
  a query parameter: `/items` rejects unknown ones (#1143).
- Static assets (#1220): `style.css`, `map.css`, `edr.css`, `app.js`, `map.js` and `edr.js` are
  served by `workbench::assets::router()` (server root) at
  `{base}/workbench/{fnv-hash}/{file}`, immutable with a weak ETag of the
  same hash (gzipped by the server's compression layer, #1500). Pages
  link them via `assets::href(base, name)` from the base URL, never a mount;
  never inline them. Only `theme.js` stays inline.
- The pages' Content-Security-Policy (#1608): `csp::Policy` is the one builder
  (the viewer, `/preview` and WMS's HTML feature info use it too; Swagger UI's
  is a constant in ds-core), and `csp::html_pages`, mounted by the server's
  `with_html_pages`, gives the workbench's to every HTML answer that has none.
  It refuses inline scripts except `theme.js`, by its hash, and inline
  `<style>`, `style=` and `on…=`: put code and rules in an asset, set styles
  from script through `element.style`. It lists the external base URL's origin
  beside `'self'`, since every link is built from the base. A page that loads
  from a new kind of source widens `workbench_policy`. Tests of pages call
  `tests/support/page_policy.rs`.
- A root-relative link goes through `workbench::is_origin_path`: a browser
  reads `/\host` and `/<TAB>/host` as another host.
- The map's look (#1220): every map colour is a `--map-*` token in
  style.css's `:root`/`[data-theme=dark]` blocks; `map.js` reads them with
  `getComputedStyle`, holds no hex colour (map.test.cjs checks) and re-reads
  them on `workbench-theme`. Floating panels are `enhanced`; a display
  override on an enhanced element needs `:not([hidden])` (the `.js
  .enhanced` rules are `!important`). The fixture starts at
  `<div class="map-panel map-raster">`.
- A route whose handler extracts a struct-shaped query is
  `errors::get_accepting(handler, NAMES)`: serde drops a name the struct
  lacks, and `NAMES` makes it a 400. 3D Tiles has its own, over the same
  `subset::unknown_parameter`, for its `{"error"}` body.
- A route whose handler reads no query is `errors::json_only_get` or
  `errors::format_only_get` (`/api`), never a bare `get`: `f` only, and
  another parameter or a repeated `f` is the 400 naming `f` (#1123). Every
  JSON 4xx/5xx through `html_errors` carries `Vary: accept`, merged into
  any `Vary` it has.
- Update README.md here, affected API READMEs and docs/ogc-api-common-matrix.md.
  Run cross-API contracts (`cargo test -p server --test common_discovery`) and the
  affected API suites. Do not require identical real production catalogs.
