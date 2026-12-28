# api-common

The shared OGC API - Common layer for the EDR, Maps, Tiles and Features
crates. It covers collection search and paging, collection descriptions,
OpenAPI fragments, error pages, the HTML workbench and the shared OGC API
root.

## What it solves

Every OGC API in MeteoCore serves the same Common resources: a landing page,
a conformance declaration, a searchable `/collections` list and a
description of each collection, all as JSON and as HTML. Four separate
copies of the parameter rules, links and pages would drift apart, so this
crate holds the one copy. It owns the HTTP side. The pure policy behind it
(search matching, extents, content negotiation, escaping) is in `ds-core`.
Engines never use this crate.

## How it works

- The `CollectionRequest` extractor validates a `/collections` query before
  any engine is consulted.
- The API crate builds the JSON for each collection from one snapshot of
  its engine registry. It passes the JSON in as a `CollectionEntry`,
  together with the CRS84 bbox and time span that the JSON advertises.
  `collections_response` then filters, sorts, pages and renders the list.
- `f` selects the representation and takes precedence over `Accept`. The
  representation is chosen before any other parameter is parsed.
- Maps, Tiles and Features build every link from the external base URL plus
  the router's `Mount`, never from a fixed path. So one set of handlers
  serves both a per-API service and the shared root. EDR builds its links
  under its fixed `/edr` mount.
- HTML pages are rendered from the JSON that the same request returns, and
  rendering runs no engine queries.

| Item | Purpose |
|---|---|
| `CollectionRequest`, `collections_response` | Validate a `/collections` query, then filter, sort, page and represent the list |
| `collection_metadata`, `parameter_names` | Common collection fields and links; the Maps/Tiles `parameter_names` member |
| `collection_operation`, `parameter_name_parameter`, `quality_parameter`, `legend_schema` | OpenAPI definitions defined once, so every block declares identical ones |
| `CONFORMANCE_CLASSES`, `conformance_classes` | The Common classes, joined with each API's own |
| `JsonQuery`, `JsonError` | Query extraction and errors that answer with a JSON `{code, description}` body, with the reason recorded for the request log |
| `Mount`, `mounts`, `rel`, `openapi_tags`, `ApiKind` | Link roots, per-API paths, registered OGC relations, OpenAPI tags, API label for logs and metrics |
| `shared` | The shared OGC API root, composed from building blocks |
| `caching` | `conditional_get` middleware: `Cache-Control`, weak ETag (`etag`), 304 on a weak `If-None-Match` match |
| `errors` | HTML error pages for browsers, the 404 fallback, JSON-only routes |
| `subset`, `map_frame` | Request rules that Maps and Tiles share |
| `workbench` | Server-rendered HTML pages for all four APIs |

## Collection discovery

`/collections` accepts the same parameters on every API. Their names come
from `ds_core::collection_search::CollectionParameter`.

| Parameter | Behaviour |
|---|---|
| `bbox` | 4 or 6 comma-separated CRS84 numbers. Matches on horizontal intersection; vertical bounds are ignored. `west > east` crosses the antimeridian |
| `bbox-crs` | CRS84 only, as a URI, CURIE or short form |
| `datetime` | An RFC 3339 instant or interval (`start/end`, `../end`, `start/..`, the dots optional: `/end`, `start/`) that must overlap the collection's temporal extent |
| `q`, `query` | Text search (see below) |
| `sortby` | Comma-separated `title` and `id` keys, each with an optional `-` for descending order. Titles compare case-insensitively; ties sort by id |
| `limit` | 1–1000; larger values are clamped. Default: 1000 for JSON, 24 for an HTML page |
| `offset` | The number of matches to skip. Default: 0 |
| `f` | `json` or `html`. Overrides `Accept` |

- A collection that advertises no spatial or temporal extent matches every
  `bbox` or `datetime` filter.
- Filters run first, then `sortby`, then paging. Without `sortby`, JSON
  lists collections by id and HTML lists them by title.
- An unknown parameter, a repeated parameter or an invalid value returns a
  400 with a `{code, description}` body. For an HTML request, the 400 is the
  catalog form, filled in as sent, with the field at fault marked.
- The JSON response has `collections`, `numberMatched`, `numberReturned`
  and `links`. The `self`, `next` and `prev` links keep every filter and
  set `f` explicitly. They include `limit` and `sortby` only when the
  request did.
- The `alternate` link always spells out `limit` and `sortby`, because JSON
  and HTML have different defaults. So an HTML page's JSON alternate is
  `?limit=24&f=json&sortby=title`.

### Text search

`q` and `query` search the title, the description, each keyword and each
theme concept id the description advertises (a WIS2 topic, #1356), but not
the id. They match each of these separately. Matching ignores case (Unicode
lowercase), normalises whitespace and treats punctuation literally. A term
or phrase must match whole words within one property or keyword. So
`q=sea surface` matches "Sea  surface", but not "undersea surface" or
"sea-surface". It also does not match a title that ends in "sea" when the
description starts with "surface". A `/` separates words like other
punctuation, so `q=weather/prediction` matches the topic
`weather/prediction/forecast/…`, and `q=weather/predictio` matches nothing.

- `q` takes comma-separated alternatives. A collection matches if any one
  alternative does.
- `query` also takes comma-separated alternatives:
  - Inside an alternative, `+` marks a required term and `-` an excluded one.
  - Unsigned words extend the term before them. Words before any sign form a
    required phrase.
  - Required terms may match different properties.
  - A sign inside a word is literal (`united-states`, `radar+hail`).
  - An alternative with only excluded terms matches every collection that
    lacks them.
- `q`, `query`, `bbox` and `datetime` combine with AND.
- An empty `query` alternative returns 400, and so does a `+` or `-` with no
  term attached.
- `q` takes at most 32 terms, and `query` at most 32 terms and phrases over
  all its alternatives (`ds_core::collection_search::MAX_SEARCH_TERMS`).
  More return 400, which keeps one search's work proportional to the
  catalog.

| Decoded `query` | Meaning |
|---|---|
| `canada +weather -extreme` | canada and weather, anywhere in the searched fields, and no extreme |
| `canada +extreme weather` | canada and the phrase "extreme weather" |
| `canada -extreme,united states` | canada without extreme, OR the phrase "united states" |
| `-extreme` | every collection whose searched fields lack extreme |

In a URL, encode a required `+` as `%2B`, because form decoding turns a bare
`+` into a space: `/collections?query=canada%20%2Bweather%20-extreme`.
Navigation links keep the operators encoded. With curl,
`curl --get --data-urlencode 'query=canada +weather -extreme'` encodes them
for you.

## Collection descriptions

`collection_metadata` builds the Common fields of a collection:

- `id`, `title` and `description`, plus `keywords` when any are configured.
- `themes` when the collection has WIS2 topics (`ds_core::discovery::topics`:
  `[discovery] wis2_topic`, else its WIS2 subscriptions): one theme of the
  scheme `https://codes.wmo.int/wis/topic-hierarchy/earth-system-discipline`
  with a concept per topic (`id` the topic path, `url` the scheme plus the
  path, `title` the hierarchy's description of its last level). The encoding
  lives in `ds_core::discovery::themes` alone.
- An HTML alternate of the caller's `self` link.
- A `license` link when a license is configured:
  - It points to the configured `url`, or to
    `https://spdx.org/licenses/<id>.html` when the title looks like an SPDX
    id.
  - Its `type` is `text/html` unless `[collections.license] type` is set.
  - A free-text title with no `url` gets no link.
- A `describedby` link of type `application/geo+json` per WCMP2 record
  describing the collection, sorted by id (`Discovery::records`: the
  configured `[discovery] wcmp2_record`, else the records a WIS2-fed
  collection learned from its notifications' `metadata_id`, at most 64),
  into the catalogue of the `Discovery` the caller passes, the server-wide
  `[discovery] catalogue`. Every API state holds that `Discovery`, built
  per accepted load over the server's one `LearnedRecords`; the shared root
  reads its first block's and adds the links once, since blocks contribute
  no record links.

The API's own fields, such as `extent`, `crs`, `styles` and `data_queries`,
are merged on top; EDR instances replace `id` and `title` this way.

`parameter_names` lists the parameters a multi-parameter raster can render,
as EDR-style `Parameter` objects keyed by their `parameter-name` value and
sorted by name. Each entry has a label and, where known, a unit and the
parameter's own time extent. RGB composites are also listed. They have no
unit, and a `description` names their channels.

### Native grid

A raster collection's description in Maps, Tiles and the shared root
states the grid its data lies on (#1237), from the engine's
`RasterInfo::native_grid` through `ds_core::ogc_extent::build_extent`:

- **Lat/lon grids** keep the Common Part 2 `extent.spatial.grid` in CRS84
  degrees, with `storageCrs` CRS84. Their `firstCoordinate` stays `null`.
- **A grid whose source states an EPSG code that is the collection's
  `storageCrs`** also gets the standard `extent.spatial.storageCrsBbox`
  and a `grid` in that CRS. Today that is a GeoTIFF whose
  `ProjectedCSTypeGeoKey` is 3067 or 3035. Both are in the storage CRS's
  units and axis order, since "all units within the spatial grid object are
  specified in the `storageCrs`" (Part 2 `spatialExtent.yaml`). EPSG:3035
  lists northing first. Cells are centred: `storageCrsBbox` is the outer
  cell edges, `firstCoordinate` is the axis minimum plus half a cell, and
  `relativeBounds` is the half cell on either side. So `cellsCount` is the
  extent over the resolution, as `/req/uad-collections/grid-description`
  gives it for area cells. This closes `/req/collection-map/desc-crs` C for
  those collections. Before, they advertised `storageCrs` without
  `storageCrsBbox`.
- **Every grid that is not lat/lon**, registered or not, carries the
  extension member `extent.spatial["meteocore:nativeGrid"]`. It is
  MeteoCore's own member, not part of any OGC standard:

  ```json
  "meteocore:nativeGrid": {
    "crs": "PROJCRS[\"Lambert conformal conic\",…]",
    "cellsCount": [949, 1069],
    "resolution": [2500, 2500],
    "unit": "m",
    "bbox": [-1060084, -1332469, 1312416, 1340031]
  }
  ```

  - `crs` is the OGC URI of the EPSG code the source states. Otherwise it
    is the CRS's WKT2 (ISO 19162:2019) from `ds_core::native_grid::crs_wkt2`.
    Each WKT2 form is checked against PROJ and pinned in its tests.
  - `cellsCount`, `resolution` (in `unit`: `m`, or `deg` for rotated
    lat/lon) and `bbox` (the cells' outer edges) are in grid order: x
    (columns, easting) then y (rows, northing), whatever axis order a
    registered `crs` defines.
  - The authority code is only ever the one the source states, never one
    derived from the parameters. TM35FIN parameters on WGS 84 are not
    EPSG:3067, which is on GRS 1980 and the ETRS89 datum.

The member exists because OGC API Maps rules out advertising a CRS
MeteoCore cannot serve as `storageCrs`, and without a `storageCrs` the
standard `grid` is in CRS84 degrees:

- `/req/collection-map/desc-crs` B: "a `storageCrs` property in the
  collection object of a geospatial collection SHALL be the URI or the
  safe CURIE for that CRS". A WKT2 string is neither.
- `/req/core/map-response` B: "The map response SHALL be in the storage
  CRS specified in the description of the geospatial resource … unless
  overridden by a specific query parameter". A custom `storageCrs` would
  make the default `/map` a Lambert conformal conic image.

So the member never changes `storageCrs`, `crs` or any declared behaviour.
Serving maps in a collection's native CRS, with a server URI for it, is a
separate decision.

## Shared OGC API root

`shared::router` composes OGC API standards as `BuildingBlock`s under one
root. The server mounts it at `/` with the Maps, Tiles and Features blocks,
in that order. The composer serves:

- `/`: the landing page, which links to the related services the server
  passes in (EDR, 3D Tiles, WMS, health and metrics)
- `/api` and `/api/docs`: one merged OpenAPI 3.0.3 document, and Swagger UI
  for it
- `/conformance`
- `/collections` and `/collections/{id}`

Each block adds its data routes, an OpenAPI fragment, landing links and
conformance classes. For each collection it serves, a block also adds a
`Contribution`. Contributions merge in block order:

- Links are concatenated, and the first block to describe a field keeps it.
- A block can claim a field it omits (`Contribution::claims`) so that no
  later block fills it in. Raster blocks claim `storageCrs`, which they omit
  when the native CRS has no OGC URI. The native grid is then in the
  extent's `meteocore:nativeGrid` member ([Native grid](#native-grid)).
- `styles` merge by id. `crs` lists are combined in block order, without
  duplicates.
- Discovery uses the bbox and time span of the block whose `extent` is kept.
- A block that serves feature items adds an `ItemsOverview`
  (`Contribution::items`): what one item is, and the properties its items
  page filters and sorts by. The first block to add one keeps it. Only the
  collection's HTML page shows it; it adds nothing to the JSON.
- In OpenAPI, the earlier block wins a name clash. Blocks keep shared
  components identical or prefix them (`features-bbox`).

A class that holds only in the shared layout goes in `shared_conformance`.
For example, Maps "Map Tilesets" needs `{map}/tiles`, which only the shared
root has. Common metadata routes use `conditional_get`, which defaults to
`Cache-Control: public, max-age=60` and adds an ETag and 304 responses;
data routes set their own ETags. Blocks reuse their per-API services' state,
so a reload updates both.

## Conformance

`CONFORMANCE_CLASSES` lists Common Part 1 `core`, `landing-page` and
`oas30`, and Common Part 2 `collections`, `json` and `html`. The
[Common Parts 1–4 matrix](../../docs/ogc-api-common-matrix.md) records each
declaration and its known gaps.

## Error pages

JSON `{code, description}` is the error contract. `errors::html_errors`
wraps the shared root, EDR, Features, Maps and Tiles routers. When a request
asks for HTML, a JSON 4xx or 5xx becomes a workbench page with the same
status. The page names the parameter at fault, when known. It links back to
the catalog, and to the collection when the failed resource lies below one.
A 5xx page shows a generic sentence, never the body. The page and a JSON
error passing through both carry `Vary: accept`, merged into any `Vary`
already set, so a shared cache keeps the two apart.

A request asks for HTML when the first `f` in its query is `html`. With no
`f`, or an empty one, it asks for HTML when `Accept` ranks `text/html` above
every other listed type; `*/*`, `text/*` and XML types do not count. This is
stricter than the rule for successful responses, which are HTML whenever
`Accept` admits `text/html` other than through `*/*`.

Handlers can add detail with `errors::ErrorDetail`: the parameter at fault,
a heading, a message, a hint, and accepted values shown as links.
`errors::not_found` is the server's 404 fallback: an HTML page for a
browser, an empty 404 otherwise. `errors::json_only_get` returns 400 for any
`f` other than JSON on routes that only serve JSON (style lists, tilesets,
tile matrix sets). It and `errors::format_only_get`, for `/api`, wrap routes
whose handler reads no query: they take `f` and nothing else, so another
parameter, or `f` given twice, is a 400 naming `f`.

## Map request helpers

Maps and Tiles share these helpers, so both parse and size a map the same
way.

- `subset` parses the OGC API - Maps `subset` grammar: repeatable,
  comma-separated `axis(low:high)` or `axis(value)`, where values are
  numbers, quoted text or `*`. An axis name is a letter, then letters,
  digits and `_`, as General Subsetting's additional dimensions are
  (`atm_pressure_hpa`, `reference_time`). Each route supplies its own axes
  and aliases, and an unknown or repeated axis is an error. `TimeSelection`
  reads `datetime` values and time subsets, including partial dates; vector
  tiles use it too. `unknown_parameter` finds a query parameter the route
  does not accept, for a 400 that lists the accepted ones.
- `REFERENCE_TIME_AXIS` is the model run of a map or map tile (#337),
  `reference_time("<EDR instance id>")` or `*` for the latest; an interval
  is a 400. A route adds it to its axes only for a collection with runs, so
  elsewhere it is the unknown-axis 400. `named_run` checks the run against
  `RasterInfo.reference_times` (unknown: 404).
- `resolve_frame` picks the frame to render, for Maps and map tiles alike,
  through `resolve_time_and_run`, which WMS GetMap and GetFeatureInfo
  resolve `TIME` and `DIM_REFERENCE_TIME` with too:
  - the time. With no run named, `render_time`: no time is the engine's
    default, else the latest time; an instant is passed on for the engine
    to snap to a time step; an interval is the latest time step inside it.
    With one, `run_time`, on the run's own times (`MapEngine::run_times`):
    no time is the run's latest step, an instant outside the run selects
    nothing, an interval the run's latest step inside it, and a run whose
    times for the parameter are none (a GRIB run without it, a derived
    parameter one of whose inputs the run lacks) nothing, whatever the
    time;
  - the run the engine renders, `resolve_parameter_reference_time`: a
    named run exactly, the latest included, else the engine's pick with its
    fallback. Then the step in it, `resolve_parameter_time`. Both key the
    rendered cache. An interval whose step the engine snaps out of it
    selects nothing, with a run named or without.

  When no time matches, Maps returns 404, map tiles 204 and WMS
  `InvalidDimensionValue`.
- `is_exact_time` and `is_fixed_run` are the rule for `immutable` on Maps,
  Tiles and WMS: the engine draws exactly the instant requested, from a
  collection without runs or the run the request named. A snapped instant,
  an interval, no time, or a run left to the engine revalidates.
- `map_frame` defines `MapCrs` (CRS84, EPSG:4326, EPSG:3857, EPSG:3067,
  EPSG:3035), each in its own axis order. It also handles `Content-Bbox`
  and converts scale denominator to resolution at 0.28 mm per pixel. The
  default longer side is 1024 px. Output is capped at 8000 px per side and
  64 000 000 px in total; larger requests return 400. The projection math
  comes from `ds_core`.

## HTML API workbench

`workbench` renders the HTML pages: landing, conformance, the collection
catalog, collection pages, EDR model-run lists and error pages. api-edr and
api-features wrap their data and item pages in the same shell (`Page`).
Every page has a JSON link and a copyable URL and cURL command for the
resource as currently filtered and paged.

- **Shell.** One bar across the top holds the brand, the workspace's four
  pages (Overview, Collections, API reference, Conformance), the API
  switcher, the theme and the HTML/JSON switch. A breadcrumb row follows on
  every page but the server's own landing page. Surfaces are neutral greys
  in both themes; the accent marks actions and the active state.
- **Workspaces.** The switcher offers the shared root and EDR. The per-API
  Maps, Tiles and Features services appear in it only on their own pages.
- **Request bar.** Below the breadcrumbs on every page, one line: the
  method and the request from the server's root, as sent, then Copy URL
  and Copy cURL, which hold the whole address. The masthead's JSON link
  opens the representation. It wraps on a narrow screen and never folds.
- **Footer.** On every page: the software's name and what it is, links to
  its source and its issue tracker on GitHub, and "Times in UTC". The
  issue link is for the software; a deployment's data is its operator's.
- **Landing page.** Centred, at most 1160 px wide. The title, a collection search and the developer's
  entry points (API reference, OpenAPI definition, conformance and each
  related service), then every link of the JSON document as a table. The
  shared root also shows its catalog as one card per group
  (`workbench::landing`): collections grouped by WIS2 topic, cut at the
  second level (`weather/prediction`), and at the third below
  `weather/surface-based-observations`, so radar and station reports are
  groups of their own. A card has the group's count, the levels below it
  that tell its collections apart, its newest data (or how far it reaches
  past now) and the topic, and opens the catalog searched for that topic.
  Titles come from the hierarchy's descriptions, with plain words for
  three of them (Forecasts, Satellite, Warnings). Collections without a
  topic are the last card, "Other". A per-site collection counts like any
  other until collections have parents (#301).
- **Catalog.** 24 collections per page, sorted by title, unless the request
  says otherwise.
  - **Head.** The title with the catalog's size and newest data, and the
    search box. Below it the landing page's groups as chips with their
    counts, "All" first: a chip searches the catalog for the group's topic,
    keeping the page's other filters, and the group a search is in is
    marked. Its narrower topics follow as links. The counts are the whole
    catalog's, whatever the search.
  - **Filters.** Area, time, the advanced expression, order, page size and
    offset are folded behind one button in the tools row, with the request
    they would send and "Apply filters". The applied ones are chips beside
    the button, each removing its filter. The results' count and the sort
    control end the row.
  - **Rows.** One card per collection: the title, which is the row's link,
    the id, and each WIS2 topic as a chip named from its group down
    (`Forecasts › Medium-range › Deterministic › Global`: the group's
    title, then every level below it, leaving out a level whose label
    repeats the one before). The chip searches the catalog for the topic.
    The shared root's page adds a badge per API serving the collection.
    Then the description, at most two lines, and fixed slots: the extents
    first (area, time, levels), then parameters or styles; feature
    collections also show an item count. Time is where the data ends, "to"
    for data reaching past now and "newest" otherwise, with the cadence. A
    dash marks a value that is not advertised. The foot has the licence,
    the WCMP2 records and every member and link of the description, folded.
  - **No match.** Says how the search reads its words, and offers the same
    search for any of the words when they matched nothing as a phrase.
- **Collection page.** Overview and metadata tabs. The metadata tab
  shows every member of the collection JSON as tables and links, including
  every link with its relation and media type. A missing member reads "Not
  advertised", and nothing is inferred.
  - **Heading.** A chip for every API serving the collection, each a link to
    that API's view of it: Maps (the map image), Tiles (the tileset list)
    and Features (the items page) as the collection's links advertise them,
    EDR (its collection page), WMS (GetCapabilities) and 3D Tiles (the
    tileset). Then the title, the description, a line on what one item is
    when the engine gives one, the keywords as chips that search the
    catalog, the WIS2 topics as chips that search the catalog for them, the
    WCMP2 records as links, and the licence with its link.
  - **Extent.** One box, a row each for the spatial, temporal and vertical
    extent, showing only what the document carries. Spatial: the bounds in
    the bbox's CRS with a Copy bbox button, and the storage CRS with its
    EPSG name. Then the native grid, read from the `meteocore:nativeGrid`
    member, else from the standard `grid` in the storage CRS's units:
    - its coordinate system when the storage CRS does not name it. A WKT2
      CRS shows its name, "no EPSG code" and the WKT2 to unfold.
    - a Resolution fact such as `2.5 km × 2.5 km · 949 × 1069 cells`.
      Metres show under 1 km. Degrees add an approximate size in km at the
      extent's middle latitude.

    Temporal: the interval, the step from the
    temporal grid's `resolution`, the number of steps, and EDR's model runs
    where the document links them. Vertical: the range, the levels in their
    unit, the reference system. "Technical details" beside it holds the
    data type, the coordinate systems and the number of items.
  - **Request data from this collection.** An entry per API serving the
    collection: what it is for, its endpoints, and ready requests over the
    collection's own extent at its latest time, with Copy and Open, then a
    link to the API reference. A request names no `parameter-name`, so it
    gets the default parameter.
    - Maps: an image of the extent, 1024 pixels wide.
    - Tiles: the tileset list, and the WebMercatorQuad tile over the
      extent's centre at the zoom where the extent spans about a tile.
    - Features: the first 10 items as GeoJSON, the request builder, and
      "Filter by" and "Sort by" chips. Each chip opens the items page with
      its builder set to that property, named in the URL fragment
      (`#filter=<name>`, `#sort=<name>`).
    - EDR, by the queries EDR offers the collection, so an example never
      asks for a query it would answer 404: for stations (`locations`) the
      locations and the whole extent; for a grid (`position`) the values at
      the centre and an area a fiftieth of the extent across; else, as for
      lightning events or a motion field, the whole extent with no time.
      Every query is a chip that opens its form.
    - WMS: GetCapabilities, and a GetMap of the extent in EPSG:3857 as the
      map's WMS mode draws it.
    - 3D Tiles: the tileset, and the 3D viewer.
  - On the shared root, the server tells the page what EDR, WMS and 3D
    Tiles serve of each collection (`shared::CollectionServices`): a
    snapshot of their registries per load, with EDR's query types. The
    collection document names none of them, and `apis` can over-claim: a
    radar volume's network inventory keeps the configured id for Features
    alone. Without the snapshot the page reads them from `apis` and gives
    no EDR example. Per-API pages show the APIs their document advertises.
- **Static assets.** The stylesheets (`style.css`, and `map.css` on pages
  with a map) and scripts (`app.js`, `map.js`) are not inlined. The server
  mounts `workbench::assets::router()` at its root and serves them at
  `{base}/workbench/{hash}/{file}`, where the hash is the FNV-1a hash of
  the file's bytes. That URL is answered `public, max-age=31536000,
  immutable` with a weak ETag (the server gzips the file), and
  `If-None-Match` gets a 304, compared weakly. Another
  build's hash still gets the current bytes, but `no-cache`. Pages on
  every API mount and on the shared root link the same URLs, so the
  browser keeps one copy. Only `theme.js`, which sets the theme before the
  first paint, and the request bar's fold stay inline.
- **Map preview.** Drawn with MapLibre over Natural Earth outlines, which
  the server serves under `/preview/vendor/`.
  - **Layout.** A collection with a map opens its Overview on it: the
    content width, `clamp(420px, 70vh, 820px)` tall, with the Extent box,
    parameters, technical details and the request guide below. Its panels
    float over it:
    - top left, the layer card: parameter, style (hidden with one style),
      level and draw mode (Tiles, Image or WMS). It folds into a pill that
      names the layer, such as "Temperature · 850 hPa";
    - top right, MapLibre's zoom beside the full-window and basemap
      buttons. The basemap popover offers land and borders, borders only
      or none, country names on or off, and the data's opacity, 0 to
      100 %, 85 % by default. The basemap is the bundled Natural Earth
      only, with borders over the data;
    - on the right edge, a level ladder for 12 levels or fewer, the
      highest in the atmosphere on top;
    - bottom left, the legend card, which folds to its title and bar;
    - across the bottom, the time bar; bottom right, the scale and a
      compact attribution naming Natural Earth and the collection's
      licence;
    - top centre, a status chip for a load, a retry or a frame without
      data. The status line, visually hidden once the map runs, is the
      live region that says the same.
  - **Full window.** The expand button fixes the map over the page
    (`position: fixed; inset: 0`); Esc closes an open panel first, then
    leaves. In the full window the wheel and one finger are the map's.
  - **This frame as an API request**, a disclosure under the map, shows
    the request of the frame drawn with Copy and Open.
  - **Phone.** Below 600 px the map is `60svh` tall, the time bar docks
    under it and the legend is a strip above the time bar. The pill opens
    a bottom sheet with the layer controls, the basemap and the opacity.
    In the full window the map and the time bar fit the screen.
  - **Theme.** Every map colour is a token next to the workbench's
    `:root` and `[data-theme=dark]` blocks in `style.css`: `--map-water`,
    `--map-land`, `--map-border`, `--map-border-halo`, `--map-ink`,
    `--map-panel-bg`, `--map-track`, `--map-buffer`, `--map-playhead`,
    `--map-window`, `--map-now` and `--map-error`. `map.js` reads the
    basemap's and the outline's with `getComputedStyle`, holds no hex
    colour, and reads them again on the `workbench-theme` event.
    MapLibre's zoom, scale and attribution take the panels' surface and
    ink. Panels are the surface at 92 % with `backdrop-filter: blur(10px)`,
    opaque without backdrop-filter or `color-mix` and under
    `prefers-reduced-transparency: reduce`.
  - **Accessibility.** Text is at least 4.5:1 and controls and the focus
    ring 3:1 in both themes. Focus is a 3 px outline 2 px out, between
    rings of the surface. Every target is at least 44 × 44 px, the
    playhead thumb included. Times, ticks and the legend use tabular
    figures. Icons are inline SVG from `icon()`, no icon font.
  - It draws with whatever the collection advertises: map tiles, Maps
    images (Web Mercator PNG) or vector tiles. On the shared root, a
    collection the WMS serves can also be drawn with WMS 1.3.0 GetMap, the
    meta-tiled path desktop WMS clients see. Map tiles
    are the default where advertised, else Maps. A "Draw with" switch
    appears when there is more than one.
  - Maps images, map tiles and WMS get parameter, style, time and level
    controls when the collection advertises them. The style select is hidden
    when there is one style. Vector tiles take none.
  - Every control applies on `change`; there is no Update button. Pan and
    zoom request a new Maps image 300 ms after the view settles, and map
    tiles follow the view by themselves. Every request reads one drawn
    state, so a pan never applies an edit that was not committed.
  - A new frame never flashes. It loads at opacity 0 as its own raster
    source and layer, below the borders, with no paint transition and no
    tile fade. Once MapLibre reports it loaded, one paint shows it and hides
    the old frame, which is removed after that paint. The visible source is
    never removed or retargeted.
  - A failed request keeps the last frame and marks it stale in the status
    line ("Still showing …"). A 503 is retried at most three times, each
    after `Retry-After` or a 1, 2 and 4 s backoff, whichever is longer. A 404, or map tiles that all come back
    empty, says there is no data at that time.
  - The legend stays, dimmed, while the next one loads. Each legend
    document is fetched once per page, and the colour bar is drawn at the
    data's 85 % opacity.
  - HiDPI: a Maps image is the map's CSS size × `devicePixelRatio`, at most
    about 4 Mpx. At a ratio of 1.5 or more, map tiles are requested at
    512 × 512 pixels (Tiles `width`/`height`) over the same 256-pixel tile
    area.
  - The status line names the time drawn: for a Maps image, the instant
    from `Content-Datetime`; for map tiles and WMS, which name none, the
    time requested, and only once the frame has loaded.
  - **Time bar.** A collection with a time axis gets a time bar under the
    map. `mapRequest` carries the axis compactly, `{start, step, count}`
    (step in seconds) for a regular grid and the list of times for an
    irregular one, and each parameter's own axis (`parameter_names[*].extent.temporal`).
    The page emits no option per time step.
    - Play and pause, one step either way, first and last frame of the
      loop, speed (1, 2, 4 or 8 frames a second; 4 at cadences of 15 min
      or less, else 2) and Loop, Bounce or Once. The last frame of a loop
      holds for 1.2 s. A `…` menu jumps to a date and time in UTC and sets
      the loop's ends.
    - The track is laid out by time: notches where frames are at least
      4 px apart, else a strip broken at gaps; day and hour ticks; the
      viewer's clock; the frames buffered; failed frames in red.
    - The loop window is a band with two handles; `[` and `]` set its ends
      at the playhead. By default it holds the last 24 frames of
      observations, or a forecast's 24 frames from the step nearest now, or
      every frame when there are fewer, at most 96. An axis counts as a
      forecast when it ends more than 10 min after the viewer's clock.
    - The label shows the time drawn, in UTC with how long ago or ahead it
      is ("25 min ago", "in 3 h"), and changes in the paint that swaps the
      pixels.
    - The map opens on the latest frame of observations, or a forecast's
      step nearest now. Every frame request names its time from the axis
      (`datetime`, or WMS `TIME`), so it is cached as `immutable` and a
      second loop asks the server for nothing new.
    - Playback shows a frame only once it has fully loaded; until then the
      current frame holds. Failed and empty frames are marked and skipped.
      Frames change with hard cuts.
    - Frames are buffered ahead only once the viewer uses the time bar:
      map tiles one frame at a time, up to K = clamp(⌊160 / tiles in
      view⌋, 2, 6); images at most 2 fetches at a time and 3 frames ahead;
      one frame under Save-Data. A frame not buffered goes first. A layer
      change drops them all; a hidden tab or a map scrolled out of view
      pauses playback and buffering; a pan pauses image playback. Before
      the first play on a metered connection the bar says about how many
      frames are to load.
    - Dragging the playhead shows buffered frames at once and asks for the
      frame under the pointer after 150 ms at rest or on release.
    - Another parameter rebinds the bar to that parameter's axis at the
      nearest instant.
    - Keys, while focus is in the map or its time bar: Space or K play and
      pause; `,` and `.` step (Shift: 10 frames), as do the arrows on the
      time slider; Page Up and Page Down a day; Home and End the axis ends;
      `[` and `]` the loop's ends; `<` and `>` the speed; N the frame
      nearest now; `?` lists them. Arrow keys on the map pan it.
    - The playhead is a native range input whose `aria-valuetext` is the
      time. Steps, pauses and errors are announced, played frames are not,
      and nothing ever plays by itself.
  - **WMS GetMap.** `CRS=EPSG:3857`, so the BBOX is minx,miny,maxx,maxy in
    metres from MapLibre's Web Mercator; `LAYERS=<collection>/<parameter>`
    or the collection layer, `STYLES`, `TIME` and `ELEVATION`;
    `FORMAT=image/png&TRANSPARENT=TRUE&EXCEPTIONS=XML`. An XML answer is
    the ServiceException it carries, and an error image (`x-cache: ERROR`)
    is never drawn. Images are sized and swapped as Maps images are. It is
    not in the no-JavaScript form.
  - The URL fragment keeps the view and the choices under the API's own
    parameter names, for example
    `#map=6/61.5/24.25&parameter-name=t&style=warm&datetime=2024-01-01T01:00:00Z&elevation=850&mode=maps`,
    and a loop window the viewer set as `window=<start>/<end>`. It is not
    written for each played frame.
    A reload or a shared link reopens them. It is written with
    `history.replaceState` at most about once a second, and never over
    another fragment such as `#metadata`.
  - On a collection page the wheel and a one-finger drag scroll the page.
    The map zooms with Ctrl or ⌘ and the wheel, and pans with two fingers.
    The locator maps of items, EDR and Features pages keep their size and
    behaviour and take the panels' styling.
  - On an items page, the request builder's **Use map view** copies the
    map's current view into `bbox` as a CRS84 box, west > east across the
    antimeridian.
- **Without JavaScript.** Navigation, metadata, JSON links, paging and basic
  text search all work. The map is not drawn; its layer card is a `GET`
  form to the collection's Maps endpoint, in the page's flow. Its only fields are Maps parameters
  (`parameter-name`, `datetime`, `elevation`), and each style has its own
  "Open map image" button. The time is a date and time input bounded by
  the axis and stepping by a regular grid's step. JavaScript adds the optional search fields, the
  map and clipboard buttons.
- **Theme.** Light, dark or system, remembered in the browser.

## Limits

- Common Part 4 Searchable Collections is not declared. Draft OGC 25-046
  also requires `sd` and `resolution`, which are not implemented.
- There is no sortables resource, CQL2 filtering or collection hierarchy.
- Text search has no ranking, quoting, stemming or language-specific
  tokenizer.
- The workbench has no HTML views of map images, tiles, WMS or 3D Tiles.
- The map preview needs JavaScript and WebGL.

## Testing

```sh
cargo test -p api-common                          # unit tests
node --test crates/api-common/tests/map.test.cjs  # map script, stub DOM and MapLibre
cargo test -p server --test common_discovery      # cross-API contracts
```

The map tests run the shipped `workbench/map.js`, the file the asset route
serves, on [`tests/fixtures/map-panel.html`](tests/fixtures/map-panel.html),
the map panel as `workbench` renders it. A unit test fails when the fixture is
stale; `UPDATE_MAP_FIXTURE=1 cargo test -p api-common map_panel_fixture`
regenerates it. api-maps submits the panel's no-JavaScript form to its own
router (`workbench_form` in its integration tests).

[`common_discovery`](../server/tests/common_discovery.rs) runs the real
EDR, Maps, Tiles, Features and shared-root routers over in-memory catalogs,
with no storage or rendering. It validates their JSON against the pinned
Common Part 2 and Part 4 bundles and the TMS 2.0 schemas in
[`schemas/`](../../schemas/README.md), and validates the shared OpenAPI
against the OpenAPI 3.0 meta-schema. It also checks paging, errors and HTML
negotiation. It mounts Maps, Tiles and Features under another prefix and
follows every advertised JSON link. Each must resolve and, apart from
cross-API links to Tiles, stay on that mount.

Contributor rules are in [CLAUDE.md](CLAUDE.md).
