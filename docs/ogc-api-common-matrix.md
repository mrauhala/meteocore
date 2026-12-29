# OGC API Common implementation matrix

MeteoCore is also a platform for experimenting with OGC drafts and informing
standards development. This matrix records observable capabilities and gaps
across its four OGC API surfaces, including draft provisions that are not yet
implemented. It is an implementation assessment, not an OGC certification or a
claim that every requirement in a class has passed its abstract test suite.

Implementation assessment updated **2026-09-17** by the text-search increment of
[#742](https://github.com/mrauhala/meteocore/issues/742), based on main
[`adbacde`](https://github.com/mrauhala/meteocore/tree/adbacde87d28c977f104cfc911f3b3a71ed27592)
plus that change. Shared discovery shipped in #741 / #739. The capability tables
describe this source revision. The production probe table below remains
**historical pre-#739 evidence**, not verification of deployment of these changes.

**Specification baselines**

| Part | Baseline used | Status of this baseline |
|---|---|---|
| 1 — Core | [19-072, version 1.0.0](https://docs.ogc.org/is/19-072/19-072.html) | Approved |
| 2 — Geospatial Data | [20-024](https://docs.ogc.org/DRAFTS/20-024.html), retrieved 2026-09-17 | Draft |
| 3 — Schemas | [23-058r2, version 1.0.0](https://docs.ogc.org/is/23-058r2/23-058r2.html), also Features Part 5 | Approved 2026-04-30 |
| 4 — Discovery within many collections | [25-046](https://docs.ogc.org/DRAFTS/25-046.html), retrieved 2026-09-17 | Draft |

The [Common repository](https://github.com/opengeospatial/ogcapi-common/tree/3828187a8fc5e98386743afcdd0c0d650855956f)
was at `3828187` when assessed. Its README still links Part 3 to draft 23-058r1;
this matrix uses the approved successor linked by the
[OGC standards catalogue](https://www.ogc.org/standards/ogcapi-common/).
The rendered drafts can change independently of these links; retrieval
fingerprints are recorded below.

**Legend:** **Yes** = the named capability is implemented; **Partial** = a
known limitation is described; **No** = not implemented; **N/A** = not applicable
to the indicated data access model; **Unverified** = insufficient evidence for
a conformance conclusion. A **Yes** on one row does not establish conformance
for its entire requirements class. Optional metadata and recommendations are
included to support experimentation; a **No** is not automatically a violation.

GRIB level-collection support (2026-09-19): an opt-in source can register up to
three separately identified collections across EDR/Maps/Tiles, sharing its
source catalog/cache. Single-level fields omit vertical extent; pressure and
model/hybrid views advertise their own hPa/ordinal axes through the existing
API-specific representations. This does not add a Common conformance class.

GRIB discovery/HTML update (2026-09-21): regular-grid bounds and native cell
resolution come from bounded header probes of each view's latest-run representative,
with unknown geometry omitted. Catalog and overview HTML now show vertical ranges,
units and available levels, preserving the EDR/Common JSON distinction. Maps HTML
can select an advertised `z` level. These changes add no conformance classes.

Schema validation update (2026-09-24): the unmodified Common Parts 2 and 4
OpenAPI bundles at `3828187` are now [vendored with provenance](../schemas/README.md)
and used by the cross-API response tests. Regular temporal grids now include
`firstCoordinate`; spatial grids explicitly report it as null because the engine
metadata does not expose sample registration or axis direction. These checks
add no conformance classes and do not supersede the historical assessment above.

Link type update (2026-10-05, [#964](https://github.com/mrauhala/meteocore/issues/964)):
the shared license link now carries a `type`, `text/html` unless
`[collections.license] type` names what its configured `url` serves, on every
API. EDR 1.2 requires `rel` and `type` on every collection link; the license
link was the one without. EDR collections also list their query end points as
`rel=data` links. No Common class changes.

Link relation update (2026-09-24, [#789](https://github.com/mrauhala/meteocore/issues/789)
Phase 0): landing pages add the registered `…/rel/ogc/1.0/conformance` relation
that Part 1 Req 13 B names, and `…/data`, next to the short `conformance`/`data`
forms Features and EDR require. Collection links follow the registered relations
of the access standards (Maps `…/map`, `…/styles`, `…/legend`; Tiles
`…/tilesets-map`/`…/tilesets-vector` by the registered tile kind). Cross-API
tileset links now follow the Tiles registries rather than the `apis` list.
Maps and Tiles build links from their router mount. No Common class changes.
The short forms Phase 0 kept beside them (`map`, `styles`, `legend`,
`tiling-schemes` and the per-API Tiles `tiles`) were removed on 2026-09-25 on
every surface, the per-API `/maps` and `/tiles` included, as no client used
them. The landing pages' short `conformance`/`data` stay: Features and EDR
require them.

Shared root update (2026-09-25, [#789](https://github.com/mrauhala/meteocore/issues/789)
Phase 1): the server root is an OGC API composing Maps and Tiles as building
blocks — one landing page, `/conformance` (the union), `/api` and one catalog in
which each collection links every access mechanism (Common Part 2 §6.2). Its
Common behaviour is that of the Maps and Tiles columns below, with two
differences: Common metadata responses carry `Cache-Control`/ETag/304 (note [3]
does not apply there), and collection fields shared by Maps and Tiles come from
Maps (first block wins). The contract suite runs every cross-API check against
it as a sixth surface. The per-API services are unchanged; the shared landing
page no longer links the per-API Maps, Tiles and Features services.

Features at the shared root (2026-09-25, [#789](https://github.com/mrauhala/meteocore/issues/789)
Phase 2): Features is the third block. Feature collections carry
`itemType: "feature"` and a GeoJSON and an HTML `items` link; other collections
carry neither, as Features Part 1 §7.1 scopes its requirements to feature
collections. A collection only Features serves is `dataType: vector` with
Features' `crs` list and CRS84 `storageCrs`. Where Maps also serves it, Maps'
extent and `dataType` win, a raster block's claim keeps a projected grid's
unknown `storageCrs` unlabelled, and discovery follows the advertised extent.
`crs` lists union in block order (2026-09-28, [#685](https://github.com/mrauhala/meteocore/issues/685)):
Features Part 2 makes a feature collection's list exactly the CRSs `/items`
accepts, and Maps' and Tiles' lists hold none Features lacks. No Common class
changes; the shared root's Common behaviour is otherwise unchanged.

Parameter discovery (2026-09-28, [#279](https://github.com/mrauhala/meteocore/issues/279)):
a multi-parameter raster's Maps and Tiles collection descriptions, on the
per-API services and the shared root alike, carry EDR's `parameter_names`
member: `Parameter` objects keyed by the valid `parameter-name` values, with
label and, when known, unit. A parameter on its own time axis adds its own
`extent.temporal` in the Common shape of the collection's extent, which is the
union. Every map and map-tile render route declares `parameter-name` in
OpenAPI. The member is an extension borrowed from EDR, not a Maps, Tiles or
Common requirement; no conformance classes change.

RGB composites (2026-09-29, [#819](https://github.com/mrauhala/meteocore/issues/819)):
a satellite collection's composites are `parameter_names` entries too, with no
unit, a `description` naming what each channel reads, and their own
`extent.temporal`, the scans every band has. EDR's own `parameter_names` does
not list them: a composite has no numeric values. The Maps and Tiles `legend`
schema is one of a palette legend or a composite's channel list.

Map tile classes (2026-10-01, [#946](https://github.com/mrauhala/meteocore/issues/946)):
`/conformance` at the shared root is the blocks' union plus the classes a
block holds only in the shared layout. Tiles adds OGC API - Maps "Map
Tilesets" there, where map tiles sit under the map resource
(`…/map/tiles`, linked `tilesets-map`) and take the Maps Scaling and
Background parameters.
The per-API Maps service, whose `tilesets-map` link points into `/tiles`, does
not declare it. Tiles DateTime is declared on `/tiles` and at the shared root;
it covers map and vector tiles, which select features as Features' `datetime`
does ([#794](https://github.com/mrauhala/meteocore/issues/794)).
The contract suite checks each declaration against the links and OpenAPI
parameters it requires. No Common classes change.

Map route parameters (2026-10-15, [#954](https://github.com/mrauhala/meteocore/issues/954)):
Maps `…/map` and `…/styles/{styleId}/map`, per-API and at the shared root,
reject a query parameter outside the list their OpenAPI operations document
with a 400 naming that list, as map tiles already did. No Common classes
change.

Query-less routes (2026-10-24, [#1123](https://github.com/mrauhala/meteocore/issues/1123)):
`/api` and the JSON-only resources (Maps styles list; Tiles tile matrix sets,
tileset lists and tilesets), per API and at the shared root, take `f` and
nothing else: another parameter, or `f` given twice, is the JSON 400 naming
`f`. `/api` serves OpenAPI JSON whatever `f` says. A tile path segment that is
not a non-negative integer is a JSON 400 naming it. The landing page,
conformance and collection operations document the 400 of an unsupported or
repeated `f`. No Common classes change.

Shared-root legends (2026-11-21, [#792](https://github.com/mrauhala/meteocore/issues/792)):
a raster collection with `tiles` and not `maps` in its `apis` has its legends
at the shared root. Each style in its description links
`…/styles/{styleId}/legend` (`…/rel/ogc/1.0/legend`), and the shared
definition describes that path. The route is the Maps block's; for such a
collection it answers from the Tiles registry with the legend the per-API
Tiles service gives. Its `…/styles` list and styled maps stay Maps' own and
404. A collection both Maps and Tiles serve is unchanged. No Common classes
change.

Paths below are relative to `/edr`, `/maps`, `/tiles` or `/features` respectively;
the shared root's are relative to `/`.
Part 4 rows concern **collection discovery**, not querying the contents of a
collection.

| OGC API Common feature | EDR | Maps | Tiles | Features |
|---|---|---|---|---|
| **Part 1 — Core** | | | | |
| Landing page with API, documentation, conformance and data links (§9) | Yes | Yes | Yes | Yes |
| `/conformance` resource (§9.3) | Yes | Yes | Yes | Yes |
| Machine-readable API definition (§9.2, §11) | Yes — `/api`, OpenAPI 3.0.3, `servers` the request's base URL when it has a path | Yes — same | Yes — same | Yes — same |
| Human-readable API documentation (§9.2) | Yes — `/api/docs` | Yes — same | Yes — same | Yes — same |
| JSON metadata representations (§10.3) | Yes | Yes | Yes | Yes |
| HTML metadata representations (§10.2) | Yes | Yes | Yes | Yes |
| Representation negotiation (§8.7) | Partial [1] | Partial [1] | Partial [1] | Partial [1] |
| Invalid supported collection parameter handling (§8.3.2) | Yes — e.g. `limit=0` → 400 | Yes — same | Yes — same | Yes — same |
| Unknown collection parameter handling (§8.3.1) | Rejected — 400 [2] | Rejected — 400 [2] | Rejected — 400 [2] | Rejected — 400 [2] |
| HTTP caching of Common metadata (§8.4, recommendation) | Yes — Cache-Control, ETag, 304 | No metadata cache policy [3] | No metadata cache policy [3] | Yes — Cache-Control, ETag, 304 |
| Cross-origin access (§8.5, recommendation) | Yes — server CORS | Yes — same | Yes — same | Yes — same |
| UTF-8 metadata (§8.6) | Yes | Yes | Yes | Yes |
| Complete Part 1 abstract-test-suite result | Unverified | Unverified | Unverified | Unverified |
| **Part 2 — Geospatial Data** | | | | |
| Collection listing `/collections` (§7.1) | Yes | Yes | Yes | Yes |
| Collection description `/collections/{id}` (§7.2) | Yes | Yes | Yes | Yes |
| Collection identifier, title and description | Yes | Yes | Yes | Yes |
| Collection keywords | Yes — configuration | Yes — configuration | Yes — configuration | Yes — configuration |
| Collection `themes`: WIS2 topic | Yes — configuration or WIS2 subscription [13] | Yes — same [13] | Yes — same [13] | Yes — same [13] |
| `describedby` link to a WCMP2 discovery record | Yes — configured, or learned from WIS2 notifications [13] | Yes — same [13] | Yes — same [13] | Yes — same [13] |
| License links | Yes — when configured with a resolvable URL; `type` `text/html` or the configured `type` | Yes — same | Yes — same | Yes — same |
| `attribution` / `attributionMediaType` | Yes — configuration: `text/html` with a provider URL, else `text/plain` | Yes — same | Yes — same | Yes — same |
| `itemType` for individually accessible items | Omitted; EDR locations require applicability review | N/A — map access | N/A — tile access | Yes — `feature` |
| Links to data access mechanisms | Yes — EDR `data_queries`, repeated as typed `rel=data` collection links | Yes — map/styles, tiles when enabled | Yes — tilesets | Yes — items, vector tiles when enabled |
| `self` links on collection list/detail | Yes | Yes | Yes | Yes |
| `alternate` links for every supported representation (§7.1.2, §7.2.2.3) | Yes [4] | Yes [4] | Yes [4] | Yes [4] |
| Spatial extent in CRS84 | Yes — engine-dependent | Yes — engine-dependent | Yes — raster or feature extent | Yes — engine-dependent |
| Temporal extent metadata | Yes — engine-dependent | Yes — raster times | Yes — raster or feature extent [5] | Yes — time-aware engines [5] |
| Multiple spatial boxes / temporal intervals for sparse data | No — one overall extent | No — one overall extent | No — one overall extent | No — one overall extent |
| Supported output CRS metadata (`crs`) | Yes — CRS84 | Yes — supported map CRSs | Yes — tile matrix set CRSs and native CRS where known | Yes — CRS84, EPSG:4326, 3857, 3067, 3035 (Features Part 2 `crs`/`bbox-crs`) |
| Native CRS metadata (`storageCrs`) | No | Partial — known CRS URI only [6] | Partial — known raster CRS URI only [6] | Yes — CRS84 |
| Native spatial bounds (`storageCrsBbox`) | No | Partial — when the source states the `storageCrs` code [6] | Partial — same [6] | N/A — storage and extent both CRS84 |
| Scale/cell-size suitability metadata (`minScaleDenominator`, `maxScaleDenominator`, `minCellSize`, `maxCellSize`) | No | No | No | No |
| Vertical extent information | Partial — EDR-specific representation [7] | Yes — interval/vrs/unit/levels grid [7] | Yes — raster interval/vrs/unit/levels grid [7] | No |
| Uniform Additional Dimensions class (§8) | No — EDR extent model [7] | Partial — no full class support [7] | Partial — no full class support [7] | No |
| Regular spatial grid description (§8.2) | No Common grid descriptor | Partial — geographic grids, and grids in a source-stated `storageCrs` [6] | Partial — same, raster only [6] | N/A — feature data |
| Native grid of any CRS (`meteocore:nativeGrid`, extension) | No — EDR's extent has no place for it [6] | Yes — every grid that is not lat/lon [6] | Yes — same, raster only [6] | N/A — feature data |
| Regular/irregular temporal grid description (§8.2) | No — EDR `temporal.values` instead | Yes — available raster time series | Partial — raster only | No — intervals only [5] |
| Additional axes such as ensemble/reference-time using the uniform extent model | No — runs are EDR instances | Yes — model runs as `reference_time` [14] | Yes — same, map tiles [14] | No |
| Collection JSON and HTML encodings (§9) | Yes | Yes | Yes | Yes |
| Complete current Part 2 abstract-test-suite result | Unverified | Unverified; native-bounds gap remains where the source states no code [6] | Unverified; same [6] | Unverified |
| **Part 3 — Schemas** | | | | |
| Logical schemas using the Part 3 JSON Schema vocabulary (§7) | No | No | No | Partial — sortables only, class declared [8] |
| Schema annotations: roles, ordering, units, semantic definitions, special nulls (§7.2) | No | No | No | No |
| Advanced property roles (§8) | No | No | No | No |
| Reference descriptions (§9) | No | No | No | No |
| Returnables schema: `/collections/{id}/schema` (§10) | No | No | No | No |
| Receivables schema for writes (§10) | N/A — read-only | N/A — read-only | N/A — read-only | N/A — read-only |
| Queryables schema resource (§11) | No | No | No | No [8] |
| Sortables schema resource (§12) | No | No | No | Yes — class declared [8] |
| `profile` query parameter and profile negotiation (§13) | No | No | No | No |
| Profiles for references (§14) | No | No | No | No |
| Profiles for codelists (§15) | No | No | No | No |
| Profiles for value domains (§16) | No | No | No | No |
| **Part 4 — Discovery within many collections** | | | | |
| Collection `bbox` intersection (§7.3) | Yes — horizontal extent [9] | Yes — same [9] | Yes — same [9] | Yes — same [9] |
| Collection `bbox-crs` (§7.4) | Partial — CRS84 only | Partial — CRS84 only | Partial — CRS84 only | Partial — CRS84 only |
| Collection `datetime`: instant, interval, open ends (§7.5) | Yes — engine extent [5] | Yes — raster extent [5] | Yes — raster or feature extent [5] | Yes — feature extent [5] |
| Collection `q`: case-insensitive terms/phrases in title, description, keywords, theme concept ids (§7.6) | Yes [10] | Yes [10] | Yes [10] | Yes [10] |
| Collection `query`: required/excluded terms (§7.7) | Yes [10] | Yes [10] | Yes [10] | Yes [10] |
| Collection page size `limit` (§7.8) | Yes — default/max 1,000; HTML default 24 [12] | Yes — same | Yes — same | Yes — same |
| Collection `next` paging links (§7.8) | Yes | Yes | Yes | Yes |
| Collection `prev` paging links (§7.8, optional) | Yes | Yes | Yes | Yes |
| `offset` paging mechanism (MeteoCore extension) | Yes | Yes | Yes | Yes |
| `numberMatched` and `numberReturned` (§7.8) | Yes | Yes | Yes | Yes |
| Combined filters before paging; links preserve supported filters | Yes | Yes | Yes | Yes |
| Scale denominator filter `sd` (§7.9) | No — 400 | No — 400 | No — 400 | No — 400 |
| Cell-size filter `resolution` (§7.9) | No — 400 | No — 400 | No — 400 | No — 400 |
| Client-selected collection sorting `sortby` (§8) | Partial — `title` and `id` [12] | Partial — same [12] | Partial — same [12] | Partial — same [12] |
| Collection-list sortables discovery (§8) | No | No | No | No |
| CQL2 collection filtering (§9) | No | No | No | No |
| Collection-list queryables discovery (§9) | No | No | No | No |
| Hierarchy `parent` metadata and navigation (§10) | No | No | No | No |
| Hierarchy filtering `parent` (§10) | No — 400 | No — 400 | No — 400 | No — 400 |
| Hierarchy depth selection `descendants=immediate/all` (§10) | No — 400 | No — 400 | No — 400 | No — 400 |
| Complete current Searchable Collections class | No — not declared [11] | No — same [11] | No — same [11] | No — same [11] |

**Limitations and interpretation**

1. Metadata routes share `f=json/html` and Accept negotiation, but do not fully
   rank competing media types by quality values. Features item routes separately
   accept media-type aliases; that does not extend every Common metadata route.
   An `f` given twice on the landing page, `/conformance` or `/collections/{id}`
   is a JSON `BadRequest` naming it on every API and at the shared root (#1121).
2. The shared extractor rejects unsupported and duplicate collection parameters
   with a JSON `BadRequest` response. Part 1 §8.3 permits some tolerance, but the
   project's stricter policy avoids misleading draft-testing clients. Unsupported
   controls such as `sd` and `parent`, and a `sortby` property other than `title`
   or `id`, return 400 rather than silently serving unfiltered or unsorted results. `offset` and `f` remain supported extensions.
   An HTML request's 400 is the catalog page with the field at fault marked, and
   every other error of an HTML request is an HTML page with the same status
   (#1132); JSON requests keep the JSON body.
3. Maps and Tiles cache rendered data responses; their Common metadata handlers
   lack the EDR/Features metadata caching middleware. This row is about metadata.
4. JSON landing pages, collection lists and collection documents carry an HTML
   `alternate` link (#307). HTML pages link to JSON. List self/next/prev links
   explicitly retain the negotiated format and all supported filters, even when the original client
   selected HTML using only an Accept header.
5. Features and vector-only Tiles now supply feature temporal extents to both
   metadata and collection search. Tiles prefers available raster times and falls
   back to feature temporal bounds. Unknown extents remain eligible under the
   draft. Feature interval endpoints are no longer advertised as a two-sample grid;
   actual raster time series retain their regular/irregular grid descriptions.
6. Native grids (#1237). A `storageCrs` other than CRS84 needs
   `storageCrsBbox`: Maps `/req/collection-map/desc-crs` C makes it a SHALL,
   and Part 2 `/rec/collections/description-extent-storage-crs-bbox` a SHOULD.
   - **Registered CRSs.** When the source states the EPSG code of the
     advertised `storageCrs`, Maps/Tiles add `storageCrsBbox` and a cell-centred
     `grid` in that CRS's units and axis order. Today that is a GeoTIFF whose
     `ProjectedCSTypeGeoKey` is 3067 or 3035. `storageCrsBbox` holds the outer
     edges, `firstCoordinate` is the minimum plus half a cell, and
     `relativeBounds` is the half cell either side. A `storageCrs` the source
     does not state as a code keeps the gap: GMGSI's recognised EPSG:3857, or
     TM35FIN or ETRS89-LAEA parameters without a GeoKey.
   - **Custom CRSs.** These have no `storageCrs`, because Maps requires one
     that is a "URI or the safe CURIE" (`/req/collection-map/desc-crs` B), and
     the default map "SHALL be in the storage CRS" (`/req/core/map-response`
     B). Without a `storageCrs`, Part 2 puts the standard `grid` in CRS84
     units, which a projected grid is not. So every grid that is not lat/lon,
     registered or not, gets the MeteoCore extension member
     `extent.spatial["meteocore:nativeGrid"]`. Its `crs` is the source's EPSG
     URI, else WKT2. Its `cellsCount`, `resolution` with `unit`, and `bbox` of
     outer edges are in grid order, x then y. It changes no `storageCrs`,
     `crs` or declared behaviour. See the api-common README.
   - **EDR.** Its collection extent has `spatial.values` (`"R720/0/0.5"`) only
     in the extent's `crs`, which EDR Core fixes to CRS84, so EDR is
     unchanged.
7. EDR intentionally retains its own string-valued vertical and timestep metadata
   for EDR 1.1. Maps/Tiles emit numeric vertical intervals, units and coordinates,
   with the dimension's `vrs` (a registered URI, or inline WKT2 as EDR uses) and a
   vertical irregular grid with `cellsCount`, so each additional dimension
   validates against the uniform-dimensions schema (2026-09-25; the contract
   suite checks it strictly, since the bundle's extension branch accepts any
   object). Advertised bboxes are normalized to the CRS84 domain on every API,
   and an extent describing no area is omitted. Geographic spatial and raster temporal
   grid descriptors exist, and spatial ones in a source-stated `storageCrs` [6].
   Regular temporal grids identify their first timestamp. Geographic spatial
   grids use the schema's nullable `firstCoordinate` because sample
   registration and axis direction are unknown from bounds and counts. A
   storage-CRS grid gives its first cell centre and `relativeBounds`. Custom
   projected spatial grids, which use the extension member [6], and general
   additional axes have no standard grid. No API advertises the
   uniform-dimensions class.
8. Features item property filters and `sortby` work on supporting engines. The
   properties `sortby` takes are the Part 3 Sortables resource,
   `/collections/{id}/sortables`, on every Features collection
   ([#683](https://github.com/mrauhala/meteocore/issues/683)); `/features`
   declares Part 3 `schemas` and `sortables`. The shared root serves the
   resource and the link for feature collections but declares neither class,
   as Req 24 wants the link on all collections. Likewise Features Part 8
   `sorting` and `features-sorting`, which depend on `sortables`: `/features`
   declares them, the shared root does not. The property filters have no
   `/queryables` resource. OpenAPI schemas and
   EDR `parameter_names` likewise do not establish Part 3 support.
9. Four- and six-number boxes are accepted; six-number input discards the vertical
   axis. Antimeridian crossing is supported. No vertical filtering is implemented.
10. `q` and `query` share whole-word/phrase matching across title, description,
    individual keywords and theme concept ids, with normalized whitespace and
    literal punctuation.
    Phrases never span properties. `query` adds required/excluded terms, which may
    match different properties, inside comma-separated OR alternatives. Operators
    apply only at the start or after whitespace; internal signs are literal.
    `q` and `query` combine with AND. Matching uses Unicode lowercase and
    alphanumeric boundaries; language-specific tokenization is unspecified by the
    draft. Negative-only alternatives are complements. Empty query alternatives
    and dangling operators return 400 (an implementation validation choice), as
    do more than 32 `q` terms, or 32 `query` terms and phrases over all
    alternatives (an implementation limit; the draft sets none).
    URL `+` operators require `%2B`; navigation preserves them. See the
    [text-search contract and examples](../crates/api-common/README.md).
11. The published Part 4 draft requires `sd` and `resolution` in addition to
    the implemented text and extent filters. Those remaining gaps and the final
    class assessment are tracked in [#742](https://github.com/mrauhala/meteocore/issues/742);
    Searchable Collections remains undeclared. Sorting, CQL2 and hierarchy are
    separate classes; their absence does not itself invalidate Searchable Collections.
12. `sortby` takes comma-separated `title` and `id` keys, each ascending or
    `-` descending; titles compare case-insensitively and ties are ordered by
    id. No collection description carries a member saying when its data last
    changed, so there is no `updated` key; any other property, or a property
    given twice, is a 400, and the collection list has no sortables resource, so the
    Sortable class stays undeclared.
    Without `sortby`, JSON lists collections by id and the HTML catalog by
    title; without `limit`, an HTML page holds 24 collections (#1141). A
    JSON/HTML alternate link spells out `limit` and `sortby`, so both
    representations of a page list the same collections in the same order.
13. An experiment for the OGC MetOcean Common profile (#1356): a collection's
    WIS2 topic is one Part 2 `themes` entry, scheme
    `https://codes.wmo.int/wis/topic-hierarchy/earth-system-discipline`, one
    concept per topic whose `id` is the topic path from the discipline level
    down (any depth), `url` the scheme plus the path and `title` the
    hierarchy's description of its last level. Topics come from
    `[discovery] wis2_topic`, validated against the vendored WIS2 Topic
    Hierarchy 1.3.0, or else from a collection's WIS2 subscriptions. A
    `[discovery] wcmp2_record` adds a `describedby` link of type
    `application/geo+json` to the record in the server's WIS2 Global
    Discovery Catalogue; without one, a WIS2-fed collection links each
    valid record its notifications name in `metadata_id`, sorted by id, at
    most 64. The shared root, `/edr`, Maps, Tiles and Features
    describe them alike, in each collection document and `/collections`
    entry, and the HTML pages show the topic and link the record. `q` and
    `query` match concept ids, `/` separating words. Without CQL2 (§9) the
    theme is not a queryable. WCMP2 records themselves encode a topic as one
    theme per level; which form serves client filtering and record matching
    is the open question this experiment reports back on.
14. Model runs (#337, following the MetOcean Maps profile discussion in
    #944): a collection with runs adds the additional dimension
    `reference_time`, with `interval`, a `description`, `definition`
    `https://vocab.nerc.ac.uk/standard_name/forecast_reference_time/` and an
    irregular `grid` of the runs, each written as its EDR instance id; past
    500 runs a regular grid when they are equally spaced, else no grid.
    `/req/uad-collections/extent-uad-definition` takes one of `definition`,
    `trs` or `vrs`, and the schema's `oneOf` rejects two, so there is no
    `trs`; Maps General Subsetting describes a dimension by its
    `definition`. Maps maps and map tiles take
    `subset=reference_time("<run>")` and `reference_time(*)`; an interval is
    a 400, an unknown run a 404, and a named run is drawn exactly: a time
    outside it selects nothing, a Maps 404 or an empty map tile. General Subsetting is not declared: the
    run is the only additional dimension a subset can select.

**Advertised conformance versus assessed behavior**

All four APIs currently return the same Common declarations:

| Common declaration | EDR | Maps | Tiles | Features |
|---|---|---|---|---|
| Part 1 `core`, `landing-page`, `oas30` | Declared | Declared | Declared | Declared |
| Part 1 `json`, `html` | Not declared | Not declared | Not declared | Not declared |
| Part 2 `collections`, `json`, `html` | Declared | Declared | Declared | Declared |
| Part 2 `uad-collections` | Not declared | Not declared | Not declared | Not declared |
| Part 3 classes | Not declared | Not declared | Not declared | Not declared |
| Part 4 `searchable-collections` | Not declared; gaps above | Not declared; gaps above | Not declared; gaps above | Not declared; gaps above |
| Part 4 sorting, filtering, hierarchy | Not declared | Not declared | Not declared | Not declared |

The emitted URIs use `http://www.opengis.net/spec/ogcapi-common-{part}/1.0/conf/…`.
EDR also lists the `https://` forms of Part 1 `core` and Part 2 `collections`,
the identifiers EDR 1.2's `/req/core/conformance` A requires (#979); the
shared list, and with it every other API, keeps `http://`.
Current draft documents use HTTPS in some identifiers; exact URI expectations
should be recorded when running their conformance tests. JSON/HTML support and
declarations in other API specifications do not substitute automatically for
Common Part 1 class declarations.

**Evidence and reproducible checks**

Shared HTTP validation, responses, Common metadata fields, navigation, declarations
and OpenAPI live in [api-common](../crates/api-common/README.md). Pure policy lives
in [collection_search.rs](../crates/core/src/collection_search.rs),
[html.rs](../crates/core/src/html.rs),
[ogc_extent.rs](../crates/core/src/ogc_extent.rs), and
[datetime.rs](../crates/core/src/datetime.rs). HTTP adapters, metadata and
conformance declarations live in the
[EDR](../crates/api-edr/src/handlers.rs),
[Maps](../crates/api-maps/src/handlers.rs),
[Tiles](../crates/api-tiles/src/handlers.rs), and
[Features](../crates/api-features/src/handlers.rs) handlers.
Their adjacent `lib.rs` routers establish the missing schema routes.

**Historical production probes, before the #739 changes**, on
`https://meteocore.app.meteo.fi` returned:

| Probe / observation | EDR | Maps | Tiles | Features |
|---|---|---|---|---|
| `/collections?q=radar&limit=2&offset=2` | 200; 2/42 | 200; 2/41 | 200; 2/42 | 200; 2/10 |
| Same page has both `next` and `prev` | Yes | Yes | Yes | Yes |
| `/collections?limit=0` | 400 | 400 | 400 | 400 |
| `/collections?query=zzzz_nonexistent_collection&limit=1` | 200; 52 matched | 200; 50 matched | 200; 54 matched | 200; 16 matched |
| `/collections?parent=zzzz&descendants=immediate&limit=1` | 200; 52 matched | 200; 50 matched | 200; 54 matched | 200; 16 matched |
| `/collections?datetime=1900-01-01T00%3A00%3A00Z&limit=1` | 1 matched | 1 matched | 4 matched | All 16 matched |
| `/collections?limit=1`, `Accept: text/html` | 200 HTML | 200 HTML | 200 HTML | 200 HTML |
| JSON list/detail link to HTML | No | No | No | No |
| `/api` advertises schema/queryables/sortables routes | No | No | No | No |

In the paging row, `2/42` means two returned out of 42 matching collections.
Counts reflect that deployment's catalog at the time. The old-date query is not
expected to return zero when collections have unknown extents. API catalogs also
differ legitimately according to enabled engines and collection configuration.

For example, use these read-only requests, substituting each API prefix:

```sh
curl -fsS 'https://meteocore.app.meteo.fi/edr/conformance'
curl -fsS 'https://meteocore.app.meteo.fi/edr/collections?q=radar&limit=2&offset=2'
curl -fsS -H 'Accept: text/html' 'https://meteocore.app.meteo.fi/edr/collections?limit=1'
```

The [cross-API contract suite](../crates/server/tests/common_discovery.rs) now
exercises equivalent fixture catalogs through all four routers, including both
raster and vector-only Tiles. It follows actual navigation links, checks combined
filters/counts/temporal adapters, validates representation links and unknown or
duplicate parameter errors, exercises text operators and phrase matching, and
compares OpenAPI and Common declarations. This
verifies the updated source behavior without depending on production catalog data.

The suite also validates successful JSON landing, conformance, collection-list
and collection-detail responses against both pinned Common bundles. It covers
regular/irregular grids, missing extents, vertical metadata, filtered and empty
pages, and navigation links. Negative controls demonstrate rejection of malformed
nested response fields. Validation resolves local references and OpenAPI nullable
types offline, with date-time format checks enabled. Standard resource paths are
independent of the current fixture mount prefixes, allowing reuse for shared-root
discovery. See the [schema inventory](../schemas/README.md) for hashes, refresh
instructions and coverage limits (including error representations and UAD).

No full OGC abstract test suite was executed for this assessment. Existing unit
and integration tests and hand-written OpenAPI documents are useful evidence,
but do not establish conformance to subsequently changed drafts.

**Standards experimentation and maintenance**

Keep implementation gaps separate from proposed changes to a standard. Useful
experiments include the EDR/Common extent representation boundary, observable
handling of unsupported discovery parameters, hierarchy navigation across API
surfaces, and alignment between collection extent metadata and search results.
Record the exact requirement identifier, specification baseline, minimal request,
expected/actual response, and whether the finding is an implementation defect,
an ambiguous requirement, or a proposed capability.

When Common behavior changes, update the relevant cells, declarations, evidence
and assessment revision in the same PR. When a draft changes, review its normative
changes before changing any status; preserve a baseline comparison in the PR.
Use equivalent fixture catalogs for future cross-API contract tests, rather than
requiring the production APIs to expose identical collections.

Related implementation work: [#739](https://github.com/mrauhala/meteocore/issues/739)
(shared wiring and conformance audit),
[#296](https://github.com/mrauhala/meteocore/issues/296) (Part 2 metadata),
[#303](https://github.com/mrauhala/meteocore/issues/303) (search metadata),
[#301](https://github.com/mrauhala/meteocore/issues/301) (hierarchy),
[#302](https://github.com/mrauhala/meteocore/issues/302) (sorting/CQL2), and
[#686](https://github.com/mrauhala/meteocore/issues/686) (Features schemas/filtering).
Older issue descriptions may target superseded drafts.

Features item paging/sorting and EDR locations paging are outside this matrix.
EDR forecast-run instances and radar site naming are not implementations of
Common hierarchical collections.

**Retrieved-document SHA-256 fingerprints**

These identify the retrieved HTML bytes; generated-page changes may also change
the hashes. They do not imply that a rendered document was built from the recorded
Common repository commit.

```text
19-072:   6fe6439128d7c2041b2f08962f591381b8e0934bf71f6683caefea0dee865133
20-024:   0a31af834522c95e0f1e15985a558a461e027d0d09f3165c6ffa61b74cb4e7cc
23-058r2: 894eac40d35da34711fa83db901b127d4b11907ba2c25eb9bf9f8564b82a7b14
25-046:   aae2a94282682a400d17d78273861423e16baaf4faf4c23c70854e6b29372248
```

### Shared HTML workbench

EDR, Maps, Tiles and Features now share the HTML shell and discovery query UI in
[`api-common::workbench`](../crates/api-common/src/workbench.rs). The query builder
uses the same Common parameter inventory as validation and OpenAPI. Current-page
JSON links retain applied filters and paging. Full metadata, themes and navigation
are presentation changes; no additional Common conformance class is declared.
Common sorting, hierarchies, `sd` and `resolution` remain unavailable and have no
active UI controls. Features item sorting is a separate, engine-advertised contract.

The workbench uses the approved design's grouped search controls and collection
overview/metadata tabs. Coverage locators visualize existing advertised extents;
they do not infer missing temporal bounds, grids or hierarchy relationships.

The HTML workflow names Common discovery **Find collections** and API-specific
data access **Request data**. Discovery filters select collections by metadata
and coverage; they do not become data-query predicates.

HTML catalog headings use the shared request bar for URL/cURL copy actions.

HTML list and detail pages hold their JSON's information (#984, for OGC API -
EDR `/req/html/content`): each catalog card adds the collection's full metadata
and links, keywords are not truncated, and landing, collection and list pages
list every link with its relation, title and type at its own href. This is a
presentation change in all four APIs; discovery and conformance are unchanged.

A collection page holds every member of its JSON as tables and anchors, never
as JSON text (#1140): styles with a legend thumbnail and each style's map,
map-tile and legend links as `<a>`; the extent with the catalog's time, cadence,
step and bounds formatting; `parameter_names` as a parameter table (the name a
request gives `parameter-name`, label, unit or "unit not provided by source",
and a parameter's own levels and times where it advertises them: no
parameter builder sets a per-parameter vertical extent yet, so a collection's
levels stay in its Extent box); `data_queries` with formats, CRS and, where
a query takes them, units; CRS lists as short names (`EPSG:3067`) with the URI
as the title. A member without a layout of its own is a collapsed nested list,
in which JSON `null` shows as `null`. Labels are
plain words with the JSON member or link relation as secondary text, and the
Overview lists each resource once. The conformance page groups the declared
classes by standard and version and links each class URI, with a class
declared in its `http` and `https` forms on one row. The JSON and the
declared conformance classes are unchanged.

The Overview (#1228) names every API serving the collection as a chip
linking to that API's view of it, puts the keywords and licence in the
heading, holds one Extent box with a row each for the spatial, temporal and
vertical extent, and ends with a request guide: per API its endpoint and
ready requests over the collection's extent at its latest time. The Extent
box shows only facts the document carries; spatial grid size and resolution
appear for geographic grids, the only ones whose `extent.spatial.grid` the
APIs advertise. EDR, WMS and 3D Tiles come from the server's registries,
since no Common member names them. This is a presentation change: the JSON,
its links and the declared conformance classes are unchanged.

Maps HTML collection overviews additionally preview actual data using the
advertised map/style endpoints. This is API-specific data access; the page’s
JSON representation remains collection metadata and Common discovery is unchanged.

Map previews update images within a stable HTML layout; pan/zoom does not
navigate or reload the collection document.

Breadcrumbs prefer resource titles. Maps time navigation consumes Part 2 temporal
grid metadata (regular resolution/count or explicit irregular coordinates); it
does not infer sampling from an interval or claim new Part 4 conformance. Optional
metadata remains visible in the metadata tab, including nested extensions,
vertical coverage, keywords and license links. Storage CRS is not inferred.

Collection advanced search starts collapsed and remembers its disclosure state
per API path for the browser session, including after search submission. Applied
filters remain visible while collapsed. Resource titles and their URLs form one
clickable link; a map endpoint notes that it covers the whole extent unless
the request sets a bbox. Country boundaries
render above map imagery with a contrasting halo, including after pan/zoom.

Catalog presentation now has compact request/search disclosures, persistent
list/cards choice, and truthful empty-page recovery without changing JSON paging.
Summaries use advertised extents/parameters/styles; temporal sampling is shown
only when explicitly supplied. No new discovery controls or conformance claims.

Features item HTML now uses generic typed properties and user-selected columns;
it no longer interprets weather property names. Paging recovery preserves the
applied request. These presentation changes add no Common conformance claims.

Item listings scroll with the page and retain every returned row. Wide-screen
layouts place the map beside results; shared page-size controls keep label and
select spacing across catalogs and items. No API paging semantics change.

Feature HTML shows flat property arrays as visible chips and nested structures
as expandable JSON. This generic presentation rule adds no API semantics.
