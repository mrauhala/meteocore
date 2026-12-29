# api-3dtiles crate — Claude Instructions

OGC 3D Tiles HTTP layer (epic #346). The chain: `VolumeEngine` (ds-core
trait) → domain types → `ds-3dtiles` encoders → this crate serves the bytes.
Encoder rules live in `crates/ds-3dtiles/CLAUDE.md`; the engine side in
`crates/engine-odim/CLAUDE.md`.

## Representations

Four products are served:

- `?representation=points` → `.pnts` (region-only tileset; `RTC_CENTER`
  self-places). Native resolution; ignores `?resolution=`.
- `?representation=isosurface` (default) and `?representation=echotop` →
  `.glb` + tile `transform` = antenna ECEF. Both share `content.glb`,
  disambiguated by `?representation=` in the content URI.
- **`voxels`** (#351) has its own `…/voxel/` sub-path (NOT a
  `?representation=` value) so the implicit-tiling URIs resolve relatively.

Capability + origin/extents are coupled in ONE field:
`VolumeInfo.voxel_grid: Option<VoxelGridCaps { origin, radius_m, height_m }>`
— `Some` ⇒ mesh + voxel products available AND cylinder origin/extents
present ("supports but no origin" is unrepresentable, never a 500). It
drives the collection JSON's `representations` array → the viewer's toggle.

- Isosurface seals with `background=Some(-32)`; echo-top uses a height ramp.
- Mesh products take `?resolution=low|med|high` (`Resolution` enum →
  voxel-grid dims: low `[128,360,48]` ≈2.2M cells, med `[256,360,56]` ≈5.2M
  — the default, high `[512,360,64]` ≈11.8M, ~12 s first compute). The tier
  is echoed into `content.uri`.
- Isosurface accepts `?threshold=20,35,50` (comma list, ≤5 values,
  sorted+deduped into the canonical `content.uri`); a list on `echotop` is
  a 400.
- Bad threshold/resolution → 400; empty result → 404. Queries extract with
  `error::JsonQuery`, never axum's `Query`: a repeated or mistyped parameter
  is this API's `{"error"}` JSON 400 (#1123).

- A query parameter a data or metadata route does not take is a 400 naming
  it: every route is `error::get_accepting(handler, handlers::*_PARAMETERS)`.
  CesiumJS adds the tileset URL's query to each content and subtree request
  (`Resource.getDerivedResource`), so those routes accept their tileset's
  whole list, unused names included; narrowing it breaks the viewer
  (`content_requests_carrying_the_tileset_query_are_served`).

## Routes (mounted at `/3dtiles`)

- `GET /collections/{id}/tileset.json`
  (`?representation=&quantity=&datetime=&min_value=&threshold=&resolution=`)
- `GET /collections/{id}/content.pnts` (`?quantity=&datetime=&min_value=`)
- `GET /collections/{id}/content.glb`
  (`?representation=&quantity=&datetime=&threshold=&resolution=`)
- Voxel trio: `GET /collections/{id}/voxel/{tileset.json,subtrees/*,content/*}`
  (`?quantity=&datetime=&resolution=`)
- Plus `/`, `/collections`, `/collections/{id}`, `/viewer`, and the viewer's
  script at `/viewer.js` and `/viewer/viewer.js` (ETag, `no-cache`).

The tileset's `content.uri` embeds the resolved quantity (+ pinned time +
min_value/threshold + representation + resolution) so the content fetch is
deterministic.

## Time-dynamic playback (#350)

- Per-timestep tilesets via `?datetime=<volume time>` (engine selects the
  nearest volume; `None` ⇒ latest). The collection JSON advertises a `times`
  manifest (`VolumeInfo.times`, RFC 3339 `…Z`, ascending; each value
  round-trips as `?datetime=`).
- The viewer uses a global six-slot queue across control changes. A slot
  covers tileset JSON AND root content loading; `fromUrl` alone is not readiness.
  JSON loads use an abortable `Resource` subclass (preserved by `clone`) with a
  timeout, so superseded/stalled metadata cannot permanently consume a slot.
  Hidden loads use `preloadWhenHidden: true` until `tileLoad`, then disable it.
  Only content-ready frames enter the cache/playback set; failures and canceled
  loads are destroyed. Track load/unload through public Cesium events.
- CesiumJS requests content from its render loop, which a browser stops for a
  hidden, minimised or covered window (#518). `watchDrawing` detects that while
  frames load: the status line says "paused", and `waitForFrameContent`'s
  timeout stops and starts over when drawing resumes. A new wait on something
  only the render loop delivers must take the watch too.
- Refresh the manifest every minute and on returning to a visible tab. Preserve
  controls, camera, cached frames, and historical seeks; follow new volumes when
  viewing latest. Guard metadata fetches against out-of-order collection changes.
- The viewer caps preload at the most recent `MAX_FRAMES` (48) so an
  unbounded source can't hold hundreds of tilesets. Frame count = the
  engine's retained volumes (`[odim] max_files`/`time_window`).

## Viewer

`GET /viewer` — a bundled CesiumJS page (`include_str!`-baked from
`viewer/index.html`, its script from `viewer/viewer.js` at `/viewer.js` and
`/viewer/viewer.js`) with collection/quantity/representation/resolution
pickers and a time scrubber (shown when >1 volume). Same-origin API base by
default; `?base=` selects another *path on the same origin* (a proxy-prefixed
mount). Other origins are ignored, so a crafted link cannot make a served viewer
render another server's data as ours (CodeQL `js/client-side-request-forgery`).
Opened from disk, the viewer targets the public instance.

- **CSP** (`VIEWER_CSP`, #1137): scripts from `'self'` and the pinned CesiumJS
  release prefix only, no inline script. `'unsafe-eval'` stays: CesiumJS 1.142
  evaluates a string while loading (render-verified: without it `Cesium` is
  never defined) and compiles WebAssembly. A CesiumJS version bump
  changes three things together: the URLs in `viewer.js` (`CESIUM_SCRIPT`,
  `CESIUM_STYLE`), the SRI hashes beside them
  (`scripts/check-cesium-sri.sh` reads them there) and the CSP prefix
  (`viewer_page_runs_under_a_csp_matching_its_cdn` pins the last).
- **Basemap:** Esri's dark gray canvas, its place names a second imagery
  layer, both to level 16 (`basemapLayer`; tile path z/y/x, no key). The host
  is in `VIEWER_CSP`'s `img-src` and `connect-src`, pinned by the same test.
  Esri requires "Powered by Esri" and the service's `copyrightText` on the map
  itself, so the credit is an on-screen one and the time bar stays above it.
- **Guarded startup** (#1137): the page has no CDN tag. `viewer.js` inserts
  CesiumJS and `widgets.css` (with SRI), so a host that silently drops
  packets cannot hold the page blank, and gives it `CESIUM_TIMEOUT_MS`
  (12 s). It also catches a failed `Cesium.Viewer` (no WebGL). Without a 3D
  view it still fills the selects and shows a panel linking each
  collection's 3D Tiles JSON and its HTML page (`rel=related`) — never a
  blank page; a CesiumJS that arrives after the timeout still starts the
  view. A `/collections` answer that is not 2xx is an error in the status line,
  never "no collections", and the panel promises volumes only above a list.
  Self-hosting CesiumJS under `/3dtiles/vendor/` is the remaining fix for
  blocked CDNs.
- **Collection page link**: `TilesState3d.collection_pages`, resolved by the
  server from the registries a site entered (shared root for Maps/Tiles,
  else EDR's mount). Never derive it from `apis`: `"features"` registers the
  PVOL network inventory under the source id, never a site.
- **Per-quantity drawing** (`src/quantity.rs`, #1137): each quantity is
  painted with the default style of its WMS/Maps/Tiles parameter layer, which
  the server resolves at load (`collection_layer_styles`) into
  `TilesState3d.quantity_styles`. `quantities[]` in the collection JSON carry
  `unit`, `legend` (`{title, unit, min, max, stops}`, sampled once per load)
  and `min_value` (5 for dBZ, `null` otherwise); the `/collections` list
  leaves the per-quantity legends out. The top-level `legend` is the
  default quantity's. A quantity a poll adds after load draws with the
  fallback `TilesState3d.colormap` until a reload, like its WMS layer.
- **Colour axis per representation** (#385): the collection document's
  `color_axes` (`COLOR_AXES`, handlers.rs) says what the colours encode, one
  entry per advertised representation; a new representation adds one.
  `REP_META.legend` in the viewer draws the matching legend.
- The viewer relabels the numeric field `min <unit>` per quantity, leaves it
  empty for non-reflectivity (a quantity change in the same unit keeps the
  value typed), and offers isosurface/echo-top/voxels for dBZ quantities only
  (the server seals them at the −32 dBZ floor). The status line reads
  quantity · view · filter · collection, so a narrow bar cuts the collection.
- Point styling: reflectivity `pointSize` by `${value}` (weak ~1 px → strong
  ~16 px), other quantities a fixed 2 px; the numeric field restyles `show`
  client-side (instant while ≥ the fetched floor; going lower re-fetches).
- View state lives in the URL (`collection`, `quantity`, `representation`,
  `min_value`/`threshold`, `resolution`, `datetime` for a historical frame),
  written with `history.replaceState`, restored on load; `?collection=` is the
  link other pages use (the collection JSON's `alternate` text/html link).
  The time slider writes on `change`, never per `input` step: Safari throws
  after 100 `replaceState` calls in 30 s.
- Voxels render via `Cesium3DTilesVoxelProvider` + `VoxelPrimitive` with a
  reflectivity transfer-function `CustomShader` (`fsInput.metadata.<q>`).

## Concurrency & caching

- `read_point_cloud`/`read_voxel_grid` are sync (blocking I/O + long CPU).
  Every content handler (points, meshes, voxels) bounds them with the **3D
  Tiles content pool** — `TilesState3d.content_semaphore`, which the server
  fills with the process-lifetime `CONTENT_SLOTS` (¼ cores, min 2) — and runs
  via `spawn_blocking`, never inline on a request worker. Never hand it the
  raster render slots: a cold multi-frame preload would hold WMS/Maps/Tiles
  slots for seconds per frame (#380). One pool for all three products bounds
  total 3D CPU whatever the mix.
- **Content cache** (`src/cache.rs`): process-global byte-bounded LRU of
  encoded content bytes + ETag, keyed (collection, product, quantity,
  datetime, params, dims, the colour ramp's fingerprint — a reload that
  restyles a quantity must miss) **plus a data-version hashed from
  `VolumeInfo.times`** (new volume ⇒ new version — "latest"/nearest-time
  invalidate without duplicating engine selection logic). Exact advertised
  times use a stable version so new arrivals retain archived frames, except
  a volume replaced in place (`VolumeInfo::revisions`, #294): it is not
  exact, so it takes the data-version, which hashes the revisions too.
  Voxel content keys the volume the engine selects instead of the requested
  instant: `VolumeEngine::resolve_volume_time` (the PVOL view's is
  `MapEngine::resolve_time`, one `select_volume_entry`), and the computation
  reads at that time. Every instant nearest one volume then shares one
  flight and one entry, so distinct instants cannot start computations of
  their own (`voxel_instants_selecting_one_volume_share_one_computation`).
  Per-key shared-result flights coalesce successes AND errors (including
  with retention disabled). A cache-owned task finishes and caches an encode
  even if HTTP waiters disconnect; RAII cleans up flights on panic. Blocking
  encodes own semaphore permits through completion.
  `[memory.caches] tiles3d_content` (default 512, 0 disables retention).
- The engine-side `VOXEL_GRID_CACHE` is the second layer (see engine-odim
  notes).
- **Cache-Control:** a `?datetime=` exactly matching an advertised volume
  time → `max-age=86400, immutable` (the viewer pins frames from the `times`
  manifest, so reloads hit the browser cache). Between-volumes datetimes and
  "latest" → `max-age=60`, and so does a volume replaced in place (#294). A
  304 costs two cache lookups, never a recompute.
- Cache metrics: `tiles3d_content_cache_*`, `pvol_voxel_grid_cache_*` in
  `/metrics`.

## Config

Add `"3dtiles"` to a collection's `apis` (only `odim-volume` supports it).
Quantities take their colours from the collection's `[wms]` styling
(`[[wms.parameters]]`, bundles, built-in parameter defaults); per-quantity
no-echo floors for the grid products are a follow-up (#350).

Viewer regression tests: `node --test crates/api-3dtiles/tests/viewer.test.cjs`
(delay metadata/content and check scheduling, failure, cancellation, refresh).
These run in CI; WebGL/render verification remains a separate check.

Point, mesh and voxel computations all use `ds-executor` admission
(`RenderJob::acquire_volume`, run with `RenderJob::run`) over the content
pool: slots come from that pool, waiters count against the 3D content
queue, bounded and apart from the raster render queue (#1610; a full queue
sheds at once), and a 30 s deadline covers
the queue wait, the engine read (entered as the `ds_core::deadline` the
voxel-grid cache fill waits under) and the encode. The raster 3 s default does
not apply to these larger products. Never take a bare content-pool permit:
the flight is cache-owned and outlives its HTTP waiters, so the queue bound
and the deadline are what end work nobody will read
(`a_queued_voxel_computation_ends_at_the_volume_deadline`, on a paused
clock). Running workers retain CPU permits on client disconnection.
Admission/deadline failures are 503 + Retry-After. Coalesced cache waiters
share the cache-owned result flight.
