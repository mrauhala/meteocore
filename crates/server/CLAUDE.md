# server crate — Claude Instructions

The binary. Config loading, engine wiring (`src/admin.rs`), CLI parsing
(`src/main.rs`), auto-collections (`src/auto.rs`), the background poll
runtime, reload, health, metrics. Read the root `CLAUDE.md` first — Critical
Rules 6 and 7 (poll runtime, ds-storage bridge) are enforced here.

## CLI flags

Hand-rolled parsing (no `clap`) in `parse_cli_args` (`src/main.rs`). Every
flag also accepts `--flag=value`.

- `--collections <id1,id2,…>` — only load these collection IDs.
- `--host <HOST>` / `--port <PORT>` — override `[server].host`/`port` (CLI
  wins over config). `BASE_URL` env still wins for link generation.
- `--ops-listen <IP:PORT>` — override `[server].ops_listen` ("Operations
  listener" below).
- `--config <PATH>` — config file path (wins over `CONFIG_PATH` env, then
  `./config.toml`). A missing `--config` path is a hard error.
- `--auto-collections <DIR>` — auto-discover collections from a directory
  tree (repeatable); see below.

**No-config boot:** if the default config path is absent AND no `--config` is
given, the server starts from built-in defaults — host `127.0.0.1`, and it
auto-scans for the first free port at/above 8000 (up to 100 ports). A port
pinned by config or `--port` does NOT auto-scan: a bind conflict is fatal.
Combine with `--auto-collections` for a zero-config
`server --auto-collections ./data`.

## Auto-collections (`src/auto.rs`, #411 phase 1)

`--auto-collections <DIR>` synthesizes `CollectionConfig`s from data files on
disk, no TOML needed.

- **Mapping:** per-subdirectory + loose files. Each immediate subdir → one
  collection; loose files in the root → grouped under the root name. The root
  may itself be a Zarr store.
- **Detection (first match wins):** zarr store
  (`zarr.json`/`.zgroup`/`*.zarr` name) → `zarr`; `*.sqd` → `querydata`;
  `*.grib2` + index sidecars → `grib` (`.idx` → wgrib2, `.index` →
  ecmwf-json; **no index ⇒ skipped** — the engine never builds indexes);
  `*.tif`/`*.h5` → phase 2, skipped (need filename-template inference + ODIM
  COMP/PVOL probe); `*.geojson` and `*.csv` → one collection per file.
- **APIs:** each collection enables ALL APIs relevant to its type (mirrors
  the `engine_type → supported_apis` allowlist): raster/grid
  (zarr/grib/querydata) get edr+wms+maps+tiles, csv gets edr+features
  (its station symbol layers, #1204, stay opt-in although the allowlist
  accepts wms/maps/tiles), geojson gets features+tiles. Rendering works without a `[wms]` block: each
  parameter layer takes its built-in default when its name and unit match
  one, and the root layer of an engine that lists parameters draws its default
  parameter's layer (#1161, #1160). A root layer on the collection's own style
  layer with no palette configured takes the built-in default of the
  engine's `RasterInfo.parameter`/`unit` (`default_generic_root_layers`,
  after every registry is built: the style builders don't see the engine).
  Otherwise generic viridis `0..1` until a colormap/min-max is set (#320);
  the load WARNs once per map collection only when the root layer, resolved
  as requests resolve it (`generic_root_layer`), still draws that fallback.
- Synthesized configs are appended to `config.collections` and run through
  the same `ServerConfig::validate()` as TOML (duplicate ids rejected).
- Resolved once at startup — reload does NOT re-scan auto roots (v1).
- Engine-config defaults come from `{QueryData,Grib,Zarr}Config::auto_*`
  constructors in `ds-core` — reuse the serde default fns, keep them DRY.
- **Symlinks are followed** (`is_dir`/`is_file` resolve them). Same trust
  model as `collections_dir`: whoever can write the scan root controls what
  is served.
- **Temporary names are skipped (#1055):** hidden folders (rsync's
  `.~tmp~`) and files `ds_core::temp_files::is_temporary` names, in the root
  and each folder; the root itself is never judged. A hidden `.name.geojson`
  would otherwise clash with `name.geojson`'s id and fail the config.

## Startup load (#317, `src/startup.rs`)

The server serves HTTP once its socket binds and its config validates. The
collections load behind it, each published to the live registries the
moment it is built, so a slow source holds only its own collection.

- `main` builds the registries empty (`load_collections(&[], ..)`, which
  builds the render caches), lists every configured collection `loading` in
  `ServerState::health` (`startup::loading_health`), starts the server's
  own loops and the watcher, and spawns `startup::load` on `poll_runtime`.
- Each configured collection is one task on `poll_runtime` that runs
  `admin::load_for_startup`, a `load_collections` of that collection alone
  over the live render caches, inside `block_in_place`: off the request
  runtime (Critical Rules 6 and 7), as a reload, without holding a poll
  worker while it blocks. At most `[server] startup_concurrency` (default
  4, 1..=64) build at once; the module doc says why.
- A derived collection waits for the collections of lower load passes its
  sources name (`startup::dependencies`, over `admin::load_pass`: base,
  nowcast, station grid, period), by id or, for a GRIB level view or a
  radar site, by the `{id}-` prefix of the config that registers it. Its
  load reads their engines from `admin::BuiltSources` through
  `LoadScope::built`, the map and Features engines of non-derived
  collections only, as the passes of one load see them, and checks names
  against the whole config (`LoadScope::all`). A failed source fails it with
  the error one load gives. PostGIS collections share one `PoolRegistry`
  across the loads (`LoadScope::pools`), as within one load.
- A polar-volume source and a collection named like one of its radar sites
  (`{base}-{nod}`) load in the order one load registers them, a higher pass
  after a lower, else the later declared after the earlier, so the same one
  keeps the id whichever load ends first. The other's id is dropped and its
  entry fails: a site "derived id collides …", a collection "id collides
  with radar site '{nod}' of network '{base}', registered first"
  (`admin::id_taken_error`). One load decides it the same way
  (`id_taken!` at the top of each pass's collection), so a reload of the
  boot config, a watched change or a recovery pass among them, keeps what
  the boot decided. A load whose every id collided publishes no engine or
  poll loop, and nothing to `BuiltSources`. Any `{network}-{alphanumeric}`
  id counts as a possible site, so a collection named so after a
  polar-volume network (`radar-composite` after `radar`) waits for the
  network's bootstrap: name site-like collections only `<network>-<site>`,
  and others so that no network's id and a dash begin them.
- `admin::publish_load` adds a load's engines to the engine lists and spawns
  their poll loops, then swaps each registry once with `rcu` (the MCP state
  follows Features), then replaces the collection's `loading` entry with its
  health entries, in place. A collection is never listed ready before every
  API serves it; `effective_health`'s live overrides leave `loading`
  entries alone. Each publish holds `reload_lock`, briefly; between them
  the load holds nothing.
- A load that panics fails its collection; a load that ends without a
  result leaves none `loading`.
- Reloads wait for the load (`StartupLoad::is_loading`, true until `main`
  has run the steps after it): the admin endpoint answers 409 at once, the
  `collections_dir` watcher, running from boot, waits for it to settle and
  then applies every change it saw once (`do_reload` diffs against the boot
  config, reusing what the load built), and the recovery loop skips its
  passes (each registers the whole accepted config again).
- The memory plan: each publish fits it again without applying it
  (`memory_plan::refit_during_load`), so the pressure valve finds a grant
  and floor for every cache registered so far. At boot, before any
  collection is built,
  `memory_plan::lower_at_boot` fits it over what is registered then and,
  in `auto`, applies only the sizes it lowers (every cache is empty, so a
  shrink keeps nothing; a partial set's larger grant is never applied). The
  governor runs from boot; its pressure valve steps throughout, its
  re-plan tick skips until the load settles: a plan fitted over the
  collections built so far would give their caches the shares of those
  still loading, which the planner keeps once requests warm them. Once the
  load settles, `main` runs the empty-start guard (`startup::verdict`, exit
  1 when every configured collection failed, except an all-remote-radar
  config), then the boot plan over every collection under `reload_lock`
  (`cache_plan::log(Boot)`, its INFO block). The delivery-delay loop starts
  at boot: an engine first seen later is a baseline.
- `/health?loaded`, the chart's readiness probe, is 503 while collections
  load until `[server] startup_readiness_grace_secs` (default 300, 0: none)
  after the load started (`StartupLoad::grace_elapsed`) with some
  collection ready or degraded: a pod whose first loads are all slow, or
  failed, serves only 404s and takes no traffic. Its `loaded` member says
  which: `settled`, `N still loading`, `N loading, none ready`, `grace
  elapsed, N still loading`.
- A load that never ends has no remedy short of a restart: reloads keep
  answering 409, and a watched change, the recovery loop and the full plan
  wait. The server serves what it built meanwhile, and `CollectionsLoading`
  fires after 15 minutes.
- While collections load, `admin::loading_cache_control` turns a 200 or
  304 with the short metadata policy or none into `no-cache`: catalogs
  grow during the load. Data policies are kept.
- Shutdown during the load: `startup::load` returns at the signal. A load
  still running cannot be stopped; once `main` holds `reload_lock` for good
  it publishes nothing.
- A collection still loading is unknown to every API (404, absent from
  `/collections`, no WMS layer).
- `startup_tests.rs` gates chosen loads with a test hook (`Loader`) over
  real fixture loads and compares the outcomes with one load of the same
  config.

## Reload & the collections_dir watcher

- `POST /admin/collections/reload` re-reads config and atomically swaps
  engines. Shared core: `admin::do_reload`. It answers 409 while the startup
  load runs.
- **Reloads never overlap (#1402).** Whoever runs one holds
  `ServerState::reload_lock` until it ends: the handler (409 when busy), the
  watcher (waits), the recovery loop (skips a cycle); shutdown takes it for
  good. hyper drops the handler's future when the client disconnects while its
  reload runs on, so the handler moves an owned guard into the `poll_runtime`
  task; the watcher and the recovery loop reload inline on a task nothing
  cancels. A new caller must hold the guard the same way. Until a reload ends
  later requests get 409 even if its client left, so a hung reload needs a
  restart. The handler waits up to 2 s (`RELOAD_LOCK_WAIT`) before that 409,
  so a request arriving while a reload has under 2 s left runs a second
  reload after it. A panic frees the lock (a Tokio mutex does not poison) and answers
  500.
- **Reload is incremental (#574).** Validation stays all-or-nothing (any
  config error rejects the whole reload, live registry untouched), but the
  build phase diffs per collection id against the last accepted config
  (`ServerState::last_collections`, derived `PartialEq` on
  `CollectionConfig`; a GRIB or GeoTIFF config changed only in its cache
  sizes counts as unchanged when its engine can take them in place, below):
  - **Unchanged → the live engine `Arc` is reused verbatim** (from
    `ServerState::engine_handles` via `EngineReuse`): poll loop keeps
    running, catalog/caches stay warm, no remote re-bootstrap. Poll-loop
    rotation is by `Arc` identity (`diff_by_identity`): reused engines are
    neither `shutdown()` nor re-spawned (either would break — #442).
  - **Cache sizes only (#1311):** a GRIB config differing only in
    `grid_cache_mb` / `message_cache_mb` / `point_index_cache_mb`, or a
    GeoTIFF one only in `tile_cache_mb`, reuses its engine when
    `resizes_caches_in_place` (`cache_sizes_only`). Its `apply_cache_sizes`
    and its `cache_plan::register_*` are staged in `LoadResult::cache_resizes`,
    not run in `load_collections`: a rejected reload leaves its caches and
    the plan as they were. A cache turned on or off, or one that would stop
    behaving like a cache built at its new size, rebuilds as before.
  - **Render caches are always reused (#1311)**, rendered, meta-tile and
    MVT, when `resizes_in_place_to` the new size; their resize is staged
    too. Built at their configured size, never with a ceiling: quick_cache
    already gives the most shards that keep 32 entries each. A style
    fingerprint change still drops them, and a disabled cache grown, or a
    size too far from the old one, is built anew.
  - **In `[memory] mode = "auto"` a reload resizes nothing the plan sizes
    (#1312).** `ReusableCaches::plan_sized` (`PlanSized::of` the new
    config) reuses each render cache no setting pins as it is, staging no
    resize; `EngineReuse::plan_sized` makes a reused GRIB or GeoTIFF
    engine's staged closure apply `cache_plan::plan_kept_grib` /
    `plan_kept_geotiff`: the config's pins, every other cache at its live
    size. The plan fitted after the reload moves them, a warm cache by a
    quarter at most; a staged shrink to the default first would evict
    what the 25 % rule keeps. `cache_sizes_only` still judges in place
    against the config's sizes: a rebuild is always safe.
  - `apply_load` takes the staged resizes after the ready guard accepts the
    load and runs them after the per-collection eviction, so a shrink keeps
    the warm entries of reused collections, not those of rebuilt ones. A
    test calling `load_collections` directly applies them itself
    (`apply_cache_resizes`).
  - **Exceptions:** `csv`/`geojson` always rebuild to reread changed files.
    A station grid keeps its engine only when its source, `elevation_source`
    and `land_mask_source` collections keep theirs (#1082, #1206).
    A nowcast whose own collection config and raster source are unchanged can
    retain its live engine, forecasts, cell history and track IDs (#604).
    Auxiliary lightning/impact/radar sources are ALL revalidated against the
    new base registries, even on reuse. The engine also checks source identity
    and the retained geometry/product contract; a rebuilt raster source or a
    changed contract forces a fresh nowcast. Equal geometry alone is not proof
    of the same source data.
  - **Staged nowcast updates:** `LoadResult` holds `DependencyUpdate`s, applied
    only AFTER the ready-collection reload guard accepts the load and BEFORE
    rotating poll loops. Never mutate a live nowcast during `load_collections`:
    a rejected load must leave its dependencies untouched. Each generation
    captures one auxiliary snapshot; in-flight work finishes with the old
    snapshot, and the next generation uses the new one. Existing products are
    not rewritten at the same anchor. Missing/wrong-kind configured sources
    still fail load validation; removing an optional join requires updating
    the nowcast config too. Chaining and declaration-order restrictions stay.
    Cache eviction follows actual engine reuse, including a candidate that
    the engine's compatibility guard refused.
  - **Cache hygiene:** previously-live collections that were NOT reused get
    their entries evicted from the rendered/meta-tile/vector-tile caches
    (`evict_collection`; matches `{id}`, `{id}/param`, `{id}-derived`).
    Global style inputs ([[colormaps]], bundles, parameter_defaults,
    colormaps_dir bytes) still drop the rendered/meta-tile caches wholesale
    via `style_fingerprint`; per-collection `[wms]` edits are deliberately
    NOT in that fingerprint — they rebuild + evict just their collection.
  - Style-only global changes rebuild NO engines: styles re-resolve for every
    collection on each load, reused engines included.
- With `[server] watch_collections_dir = true` (default off), a filesystem
  watcher (`notify`) triggers the same reload on add/edit/remove — debounced
  (`watch_debounce_ms`, default 500), running on the background
  `poll_runtime`, keeping the live registry if the new config is
  invalid/empty. The same flag also watches `colormaps_dir` when set (#571):
  a palette edit runs the full reload, which rebuilds the palette registry
  and drops the rendered/meta-tile caches via `style_fingerprint`. Under
  `colormaps_dir` there is NO extension filter (palettes span
  .toml/.cpt/.pal/.txt/.clr/.sld and `.disabled` renames must retrigger);
  `collections_dir` events keep the `.toml`-name filter. Watch roots are
  resolved once at boot — re-pointing either dir needs a restart.
- **Filter watcher events by `event.kind`, not path alone.** notify's inotify
  mask includes IN_OPEN; do_reload itself reads every `.toml` and every
  palette file, so a path-only filter creates a self-sustaining reload loop
  (#424). Drop `Access(Open/Read/Close(Read))` and `Modify(Metadata)`; keep
  create/remove/rename/data-write/CLOSE_WRITE.
- **Trust model:** the watcher's reload is authorized by filesystem write
  access to the watched directories (`collections_dir`, `colormaps_dir`), NOT
  the HTTP `ADMIN_TOKEN` that gates the reload endpoint — different control
  planes. Anyone who can write a collection file already controls what the
  server serves; anyone who can write a palette file controls served styles.
  When the watcher is enabled and `ADMIN_TOKEN` is set, a startup WARN makes
  the asymmetry explicit, naming the watched dirs. Keep them writable only by
  trusted principals; avoid shared/NFS mounts for them.

## Derived parameters (#897, #948, #898)

`derived_wrapped` registers grib/querydata/zarr/netcdf engines (each GRIB
level view too) wrapped in `ds_core::derive::Derived::with`, with the
collection's `Derivations`: wind unless `derive_wind = false`, geopotential
height (grib/zarr/netcdf) unless `derive_geopotential_height = false`,
relative humidity and dew point unless `derive_humidity = false`; with all
off the engine registers unwrapped. Styles are resolved from the wrapper's
`RasterInfo`, so a derived speed layer gets the built-in `wind_speed`
default, a derived height the `gh` default, a derived relative humidity
`humidity` and a dew point the temperature default. The wrapper logs one
INFO line per candidate (`Collection 'x': wind u/v: …`,
`Collection 'x': geopotential height z: …`, `Collection 'x': humidity 2t:
…`) at load and when its outcome changes. Wrappers live in
`LoadResult::wind_by_id` / `ServerState::wind_handles` (configured id →
registered id): a reused engine keeps its wrappers through `EngineReuse::wind`,
so the registered `Arc` is the same after an incremental reload (a nowcast
compares its source by identity) and the load log is not repeated.

## Reverse-proxy base URL (`trust_proxy_headers`, #12, #1403)

Absolute self-links (landing pages, `collections`, GeoJSON `links`, WMS
GetCapabilities OnlineResource/legend URLs, 3D Tiles docs, …) are built from a
base URL. By default it is resolved once at startup: `BASE_URL` env >
`[server] base_url` > `http://{host}:{port}` — wrong behind a reverse proxy.

`[server] trust_proxy_headers` names the header family the proxy manages
(`ds_core::proxy::TrustedProxyHeaders`, #1609): `"x-forwarded"` (steps 2 and
the prefix below) or `"forwarded"` (step 1 only: RFC 7239 has no prefix
parameter). The other family is ignored, since a proxy that overwrites one
usually passes a client's own headers of the other through. `true` honours
both in the order below, as before #1609, and is deprecated: a WARN at boot
and on every reload (`ServerConfig::security_warnings`, in `from_file`'s
warnings). `false` is the default. With a family named, the base's origin is
resolved per request:

1. RFC 7239 `Forwarded` — `proto=`/`host=` of the **last** element across
   **all** header lines (the closest trusted proxy; proxies append, RFC 7239
   §4, possibly as a line of their own after a client's),
2. `X-Forwarded-Proto` + `X-Forwarded-Host` (+ optional `X-Forwarded-Port`):
   the first value of the first line, on the trust that the proxy overwrites
   them,
3. the static fallback above.

A valid `X-Forwarded-Prefix` (#1403) is the base's path: the prefix a
gateway stripped before proxying (`/open/edr/collections` at the gateway
reaches `/edr/collections` here, and links go back under `/open`). It is
appended to a forwarded origin and **replaces** the static fallback's own
path, so `base_url = "https://gw.example.org/open"` plus the header `/open`
is never `/open/open`. Replaced, not nested: with `base_url =
"https://host/meteocore"` behind an outer proxy that strips `/meteocore` and
forwards no host, an inner door sending `/open` gives `https://host/open/…`.
Without a valid prefix the base keeps its path: none after a forwarded
origin, the fallback's otherwise. Validation (`sanitize_prefix`): exactly one
header line with exactly one value — two lines or a comma list are ignored,
because proxies that strip a prefix disagree on overwrite versus add
(Traefik's StripPrefix and Spring Cloud Gateway add, leaving a client's value
first) and nested strips have no agreed order — at most 128 bytes, a leading
`/`, one trailing `/` trimmed (`/` alone is no prefix), and every segment
non-empty, not `.`/`..`, unreserved characters only (`A-Za-z0-9-._~`, so no
`%`-escapes). Anything else is ignored, never an error.

The pure resolver is `ds_core::proxy::resolve_base_url` (framework-free; its
closure returns every line of a header). Every HTTP caller goes through
`api_common::request_base_url`, which passes `headers.get_all(name)`; never
call the resolver with `headers.get` (first line only), or a client's own
`Forwarded` line decides the links. Each API crate wraps it in a small
`request_base_url`. A server-built URL must come from it or be
document-relative: a root-relative `/…` loses a stripped prefix. OpenAPI
documents get `servers` (`api_common::set_openapi_servers`) only when the
base has a path — the one case where the default `/`, resolved to the
origin's root, is wrong; without a path `/` resolves against the address the
client used, where the static base may be `http://0.0.0.0:8000`. The static
preview shell (`preview/index.html`) is templated per request: its
`/preview/` asset URLs go below `ds_core::proxy::path_of(base)`,
root-relative so its CSP's `'self'` holds, and `app.js` finds the manifest
beside its own script URL. Both follow a `base_url` path even with
`trust_proxy_headers` off, as every absolute link already does: direct
internal access to a server whose `base_url` has a path loads the preview
from that path. `tests/common_discovery.rs` (`forwarded_prefix_…`) crawls
the shared root, EDR and the per-API services through a `/open` gateway;
keep new link builders inside that crawl.

**Security:** default false because forwarding headers are
client-controllable. Even when enabled: host values are sanitised
(whitespace/slashes/`@`/non-ASCII rejected, at most `MAX_HOST_LEN`, 260
bytes: a DNS name, a trailing dot and a port, #1532), scheme restricted to
http/https; malformed headers fall through to the next source. Enable only
when a trusted proxy sets/overwrites these headers, the proxy strips
`Forwarded`/`X-Forwarded-*` on untrusted client requests, and clients cannot
reach the backend directly — otherwise a client could spoof the emitted
self-links (open-redirect risk downstream). `X-Forwarded-Prefix` is one of
these headers: the proxy must set it, or remove a client's own, on every
route, as for `Forwarded`. **Upgrade note:** a deployment that already had
`trust_proxy_headers = true` honours it, as `"x-forwarded"` does, and many
proxies pass a client's value through by default — nginx `proxy_pass`,
ingress-nginx without its annotation, Caddy, Traefik before 2.11.14 / 3.2.1
(which then started dropping an untrusted one). A client value that passes
through changes only the links in that client's own response. The one
MeteoCore cache that stores a link-bearing document, WMS GetCapabilities
(#1482), keys it on the resolved base URL, so it is served only to requests
whose headers resolve to the same links. It holds at most four documents and
builds two at a time: forged values cycle the documents, never the static
base URL's (#1609), and queue for the builds. That bounds documents, not
bytes, since every link repeats the host. The other server-side caches hold
rendered images, MVT tiles and 3D Tiles binaries (tileset JSON links its
content relatively and is rebuilt per request); metadata and HTML are built
per request, and `caching::conditional_get` only hashes. Responses do carry
`Cache-Control: public`, so a URL-keyed shared HTTP cache that sees
unsanitised headers could hand one client's links to others — the proxy must
own the header.

## Request log (`request_logging_middleware`)

One INFO `request` line per HTTP request (`admin::request_logging_middleware`;
fields listed in its doc comment and the README's Structured Logging section).
`user_agent` and `referer` (#995) are client-controlled: each is decoded
lossily, cut to `MAX_LOGGED_HEADER_LEN` (256) bytes on a char boundary, and
logged as `""` when absent, like `query`, which is cut to
`MAX_LOGGED_QUERY_LEN` (1024) bytes and then marked with `…` (#586). The referer drops everything from
the first `?` or `#`, since the query and fragment can carry tokens. Both stay
log-body fields: `docker/alloy/config.alloy` must never promote them to Loki
labels (unbounded cardinality), nor `client_network`.

The client's address is never logged (owner's decision, #995); do not add an
option for it. `[server] log_client_network` (default off, re-read on reload)
adds `client_network`, its /24 or /48 (`ds_core::proxy::client_network`).
`client_network_middleware`, outside `with_request_layers`, resolves it and
passes on only the network. The client is the one `proxy::client_address`
reads from the trusted family, always the **last** element, since proxies
append to `X-Forwarded-For` (unlike `X-Forwarded-Host`, which they overwrite);
else the `ConnectInfo` peer. Off, the line has no such field.

## Secrets in logs and `Debug` output (#1609)

- A configured location (`data_path`, `endpoint`, a feed or STAC URL) is
  logged, or put in an error, through `ds_core::redact::url`: scheme, host,
  port and path, never userinfo or query. A reqwest error names its URL, so
  log it `.without_url()`.
- A setting that takes a URL is a `ds_core::redact::SourceUrl`: it reads as
  the `str` it holds and its `Debug` is redacted, so its struct derives
  `Debug`. It has no `Display`, so a message must choose `redact::url`.
- A struct holding a password, token or DSN has a hand-written `Debug` that
  destructures `Self` exhaustively (`ServerSettings`, `McpConfig`,
  `PostgisConfig`, `Wis2Config`, `ds_wis2::SubscriberOptions`,
  `engine_postgis::PostgisEngineConfig`, whose DSN goes through
  `redact_db_url`): a new field does not compile until it is shown or
  redacted. A field naming a variable (`token_env`) shows only what can be
  one.
- `ds_core`'s `config/redaction_tests.rs` plants a secret in every string
  field serde knows of `ServerConfig` and fails on one its `Debug` prints. A
  new string setting is a `SourceUrl` or goes on the test's list of plain
  text.
- A TOML error is shown by `redact::toml_error`: file, line, column, table
  and key, never the line. toml's own `Display` quotes it.
- An error that may name URLs, as object_store's does, is shown through
  `redact::text`; reqwest's and object_store's through `redact::error_chain`,
  which adds the causes their `Display` leaves out (DNS, connection, TLS,
  #16) and redacts them all. `ds_storage` does so where it turns one into a
  `StorageError`, and ds-wis2 names a notification's link by `redact::url`.

## Render admission and deadlines

`ds-executor` owns process-wide render slots and the waiting queue, preserved
across registry reloads. The slot count is `[server] render_concurrency`
(1..=512, validated at config load; default 2× CPUs, min 8), fixed by
`admin::init_render_concurrency` in `main` before the first
`load_collections`, which is the first reader of the slots — keep that order.
A reload cannot resize the slots: a changed value logs a restart WARN, and
`render_semaphore_total` keeps reporting the live count.
`MC_RENDER_QUEUE_CAPACITY` defaults to 3× slot count;
full queues shed immediately with 503 + Retry-After, and cached bytes bypass it.
`MC_RENDER_TIMEOUT_MS` defaults to 3000 for raster work and MVT encoding. The
absolute deadline includes memory and semaphore waits, blocking-pool dispatch, engine
read and normal encoding. 3D points, meshes and voxels wait in a queue of
their own (`tiles3d_queue_*`, #1610) for the 3D Tiles content pool, with a 30 s
compute budget. Synchronous CPU work cannot
be preempted: it retains its CPU/memory permits after timeout/disconnect until
completion. Pending blocking jobs are aborted before they start.

`render_queue_depth`, `render_queue_capacity`, `render_queue_rejected_total`,
and `render_deadline_exceeded_total{stage}` are exposed in /metrics and
Grafana. `metrics_handler` builds one body at a time on the blocking pool and
serves it to scrapes within `METRICS_BODY_AGE` (1 s, #1610); only
`encode_metrics` takes the budgets' peaks. A test that reads what it just
changed calls `encode_metrics`. Immediate 503s are `render_queue_rejected_total` plus
`render_budget_rejected_total{reason="oversize"}`; expiries are
`render_deadline_exceeded_total`, `stage` `queue` (waiting for memory or a
slot) or `render` (after admission), and an expired memory wait is also
`render_budget_rejected_total{reason="deadline"}`.
`render_duration_seconds{api,collection,outcome}` (#466) is fed by the
`ds_executor::RenderTiming` extension in `metrics_middleware`; `apply_load`
drops the series of `(api, collection)` pairs a reload removes (#446). The
same extension's phases feed `render_phase_seconds{api,phase}` (#147):
queue, engine, colorize, assemble (WMS), palette (PNG), encode, one sample
per phase a served render ran. The last four also feed
`render_image_seconds{phase,format,megapixels}`, at most 70 label sets, and a
meta-tiled view's tiles `wms_view_tiles{source}`. No `collection` label: queue wait belongs to the shared
slots, the per-collection tail is `render_duration_seconds`, and fixed labels
need no reload pruning.

## Request layers

`admin::with_request_layers` wraps the whole router, innermost first: a
caught handler panic (`CatchPanicLayer`), `metrics_middleware`,
`request_logging_middleware`, `correlation_id_middleware`, CORS and
compression. The panic layer must stay inside metrics and logging: a panic
then answers the generic JSON 500, counted in `http_requests_total` and in
the request log, and logged at ERROR inside the request's `http_request`
span, which carries its request id. Outside them, a panic unwinds past both
and the client's connection just closes (#1500 M5). A new layer that should
see every answer goes outside the panic layer.

`main::with_html_pages` sits inside them: the HTML 404 of an unknown path, and
the Content-Security-Policy and `nosniff` of every HTML answer without a
policy of its own (`api_common::csp`, #1608). `frame-ancestors 'none'` there
keeps other sites from framing a page; WMS's HTML GetFeatureInfo leaves it out.

## Listener (`src/listener.rs`)

`main` serves the router through `listener::serve`, never `axum::serve`:
axum builds hyper-util's connection builder without a timer, and hyper then
runs none of its timeouts. `listener::serve` is axum's accept loop and
graceful shutdown, HTTP/1 and h2c by prior knowledge side by side, with
upgrades, plus a `TokioTimer` and these bounds (`ConnectionLimits`, whose
`Default` is the constants):

- `HEADER_READ_TIMEOUT` (130 s): an HTTP/1 request head, and the wait for
  the next one on a keep-alive connection (hyper runs one timer for both,
  so it is also the idle limit). `ProtocolDeadline` applies it to the first
  bytes, which hyper-util reads before hyper's timers start to choose the
  protocol. It is above the idle-upstream defaults of common proxies (60 s
  nginx and cloud load balancers, 90 s Go-based proxies such as Traefik,
  2 min Caddy), so a proxy closes its own idle connections first.
- `HTTP2_KEEP_ALIVE_INTERVAL` (30 s) and `HTTP2_KEEP_ALIVE_TIMEOUT` (30 s):
  a connection nothing has been read from for the interval is pinged, and
  closed when the ping goes unanswered for the timeout, which also ends one
  whose peer stopped reading the socket. Closing a connection drops the
  responses it holds, and with them their EDR response budget.
- `WRITE_STALL_TIMEOUT` (60 s, nginx's `send_timeout`): `WriteStall`, an
  IO wrapper around `ProtocolDeadline`, fails a write still pending with no
  byte of it taken after that long, and hyper closes the connection: a
  response its client stopped reading, over HTTP/1 or HTTP/2 (hyper has no
  write timeout). A write is pending only once the socket's send buffer is
  full; any byte written stops the timer, so a slow download that keeps
  progressing is never cut, however long it takes.
- `HTTP2_MAX_CONCURRENT_STREAMS` (100, hyper's default 200): an HTTP/2
  stream whose peer answers pings but grants it no flow-control window
  holds its response until the connection closes, since hyper has no
  per-stream send deadline (it holds the body's chunk while it waits for
  window). The cap bounds how many such responses one connection holds.
  100 is the least RFC 9113 recommends; browsers reach this h2c listener
  only through a proxy, which opens another connection when it needs more.
- `BODY_READ_TIMEOUT` (60 s): `request_body` wraps a non-empty request
  body in tower-http's `DeadlineBody`, counted from the head, so a handler
  reads its body first. A read past it fails: axum's extractors answer 400,
  rmcp 500. Only `/mcp` reads bodies (behind its bearer guard; rmcp caps
  them at 4 MiB); `/admin/collections/reload` and every GET answer without
  reading one, and hyper then closes a connection whose body it cannot
  drain at once. axum's `DefaultBodyLimit` (2 MB) bounds its extractors'
  bodies; no route uses one today.
- `MAX_CONNECTIONS` (4096, half `fd_limit::MIN_OPEN_FILES`): one semaphore
  permit per connection task; at the cap the accept loop waits for one to
  close, new connections queue in the kernel's accept queue, and a WARN
  says so at most once a minute. A proxy pools tens of connections, so the
  cap is reached only by a flood or a leak; at the open-file floor it
  leaves the engines' files half the descriptors.

No timer runs while a response is computed, nor while it is written and its
client takes it, so a slow EDR query, a large map or MCP's SSE streams
(`legacy_session_mode`, 15 s SSE pings) are never cut by them. The tests
drive `serve_connection` over `tokio::io::duplex` on paused time, so they
run the production limits: a pipe small enough that a response fills it,
and a client that stops reading, or reads just inside the timeout. `serve_connection`
gives each request its peer address as `ConnectInfo`, which only
`client_network_middleware` reads. A reverse proxy in front keeps
its own header, idle and response timeouts.

## Operations listener (`[server] ops_listen`, #586)

Off by default. Set, `main` binds a second `listener::serve` beside the public
one, before loading; a failed bind is fatal.

- `operational_routes` is the one place that mounts `/metrics` and `/health`:
  the public router gets `/health`, and `/metrics` only without `ops_listen`;
  the operations router gets both and nothing else. The landing page drops
  its `/metrics` link with it (`related_services`).
- The admin routes and `/mcp` stay on the public port: each has its own token
  and failure budget, and reload scripts already call them there.
- Its layers are `with_ops_request_layers`, the public ones without CORS, so
  scrapes are still counted and logged, but no web page can read a loopback
  `/metrics` through a visitor's browser. At most `OPS_MAX_CONNECTIONS` (64).
- It gets no shutdown signal: it answers until the process exits, through
  the drain and the state flush.
- Fixed at boot: `init_ops_listen` keeps the file's value and a reload that
  changes it WARNs. With `--ops-listen` the file's value is unused, so no WARN.
- `tests/ops_listener.rs` runs the binary with and without it. The chart sets
  it through `opsPort`.

## Memory plan (#1306)

- `cache_plan.rs` owns `/admin/cache-plan`, the INFO block and the plan
  gauges, all from `cache_plan::snapshot`. Both the endpoint and the block
  call `admin::refresh_metrics` first: a process-wide cache exists only
  once read. The snapshot drops collection- and source-scoped entries whose
  id is not in `last_collections` (a replaced engine a request still holds).
- `register_render_caches` runs after every accepted load (`main`, at boot
  before `memory_plan::lower_at_boot` and once the startup load settles,
  when it logs the boot block,
  `apply_load`, the test `build_state`). Per-collection caches register in
  `load_collections` right after their engine is pushed, reused engines
  too, except a reused GRIB or GeoTIFF engine, which registers in its
  staged `cache_resizes` closure once the load is accepted (#1311);
  registering an owner again replaces its entry.
- A recovery-loop reload logs the block only when the plan changed.
- `cache_plan::snapshot` runs `plan::check_rows` and logs each new
  `Shortfall` at WARN (#1309), so a reload that shrinks a cache below its
  demand warns from the plan log; engines warn from their own publishes.
  `cache_demand_bytes` and `cache_demand_ratio` have one series per plan
  row with a demand, `collection` empty for a process-wide cache, reset
  every scrape; the ratio has none for a disabled cache.
- The plan test runs in a child process: the `MC_*` statics read the
  environment once.
- `governor.rs` (#1315), the memory governor: a step every 15 s on
  `poll_runtime`, under `reload_lock.try_lock()` like
  `radar_recovery_loop`, the gate read first without it. State is one
  static `Governor`: the valve's timers and ceilings (`caps`, each with
  the `SizeSource` it was set under), the refused resizes (keyed on
  capacity, grant, in-place least and whether capped), the last records.
  Never hold its mutex across `memory_plan::apply*` or a purge: `apply`
  calls `governor::capped` (a reload keeps the valve's ceilings, never
  below the floor or a range's `min`). `cache_plan::log` calls
  `reconcile` before the plan is applied (drops superseded ceilings, and
  every ceiling where the valve has no total, released for the next tick
  to give the grant) and `fitted` after, except on a recovery pass, so a
  reload restarts the tick's 5 minutes and forgets refused resizes while
  a recovery pass, which `radar_recovery_loop` can run every 5 minutes,
  never puts the tick off. Restores run on their own clock
  (`restored_at`). Ceilings and timers carry over a reload and are
  dropped when the gate closes. The valve at its floors counts nothing,
  purges at most every 10 minutes and WARNs at most every 30.
  `serve_reload` waits up to 2 s (`RELOAD_LOCK_WAIT`) for the lock before
  its 409, so a governor step never turns a reload request away. A stored
  ceiling is never below the floor: `capped` and the tick
  (`decide::floor_ceilings`) raise it, so a restore steps up from the
  floor. A shrink the valve's relief finds refused keeps no ceiling, and
  `stuck_block` names it. The tick logs the plan's
  WARN block through `memory_plan::log_new_warnings` (only when its cuts
  change), never `log_warnings`, which would WARN every 5 minutes. The
  valve reads `jemalloc::resident_bytes` and purges with
  `jemalloc::purge` (`arena.4096.purge`, a void mallctl called through
  tikv-jemalloc-sys: the ctl crate's typed write passes a value, which
  jemalloc refuses with EPERM).
  Elastic memory (#1314) is one more step of the tick, as `[memory]
  elastic` says (`governor::elastic_mode`: `AcceptedLoad::memory_elastic`,
  off outside `auto` and wherever the gate is closed). After `apply_tick`
  the tick snapshots the rows again and `run_elastic` weighs them
  (`elastic_inputs`: a borrower's value at its best depth,
  `decide::best_depth`, from window ghost hits × miss cost ÷ the depth's
  bytes, ghost hits being cumulative by depth and never summed; a lender's
  `decide::lend_value`, the higher of that and hits × cost ÷ capacity;
  borrowing only with fills timed in the window; floor = `floor_of` and
  `least_bytes`, ceiling = `Grant::ceiling_bytes`, need = the grant's
  expected use when under its size; grant, offset, used, idle; `decays`
  false for a spared cache and a `Churn::prewarmed` one) and
  `decide::elastic` decides the moves in order: reclaims (a cache below
  its grant, from the lowest-valued borrower, at 1 ×), borrows (the pool's
  headroom first, a lender at value 0, then caches at 2 ×; none unless
  `Rules::may_borrow`, resident under 90 % of the total) and, applied
  only, idle decays to the pool. Rules and parameters are
  `decide::ELASTIC_*` and `DECAY_*`. Under `report` nothing is applied
  and the ledger stays empty; under `off` nothing is weighed.
  Applied, `apply_move` resizes the lender then the borrower through
  `ds_cache::plan::apply`, gives the lender back what the borrower could
  not take, and books what the borrower gained in `Governor::ledger`
  (`governor/ledger.rs`, pure: a list of `Loan { borrower, lender, bytes
  }`, either side a cache `Party` or the pool, `None`), in place, a move at
  a time, through a `WithLedger` closure, never with the lock held over a
  resize. A cache's offset, borrowed less lent, is what the tick
  (`elastic_grant` in its `wanted`) and a reload's `capped` add to the
  grant, so the 10 %/64 MiB re-plan never pulls a moved cache back.
  `keep_ledger` runs at every tick and before a reload's plan
  (`reconcile`): outside `apply` it clears the ledger; in `apply`
  `reconcile_ledger` ends the loans of a cache whose source or configured
  size changed, `forget_elastic` (from `do_reload`'s stale list) those of
  a rebuilt or removed collection, `bound_ledger` holds each offset to
  floor and ceiling and the loans' expected use to the pool, the
  lowest-valued counterparts shedding first, and `ledger_holds` checks
  the invariant (borrowed = lent, no empty or self loan, expected use
  within the pool), clearing the ledger with a WARN should it ever break.
  Ending a cache's loans always ends both sides (`Ledger::drop_cache`).
  The valve's `relief` first takes loans back (`take_back`: each
  borrower, lowest-valued first, shrinks by the excess still uncovered,
  in whole MiB, plus the capacity it holds nothing in, at most what it
  borrowed; after the resize `Ledger::release_part` gives back what the
  shrink took off, pool loans first, its lenders' share becoming their
  loans to the pool; a refused shrink keeps its loans and lands in
  `Relief::refused`), and lowers the others to 90 % only when that does
  not cover the excess, ending the loans of each cache it lowers
  (`Ledger::end`): the restore climbs to the planned size, and elastic
  memory borrows above it again by its steps once no ceiling holds. A
  take-back sets `Governor::borrow_held`: `tick_rules` keeps borrowing
  off (`decide::borrowing`) until `Pressure::may_restore`, the restore's
  10 minutes under 90 %; returns (`MoveKind::Return`, a cache no longer
  idle taking back its `Ledger::lent_to_pool` at the restore's pace,
  never past its owed `-offset`) and recalls (below) need only under
  90 % and no hold. The tick lifts every cache with a loan before or
  after `keep_ledger`, so `tick_target` applies its grant plus offset
  exactly; elastic headroom is `held_use`, each cache at the larger of
  its capacity and its target, while `bound_ledger` and `ledger_holds`
  keep `expected_use` at the targets. A reload's `memory_plan::replan`
  bounds the ledger against its own plan (`governor::bound_to`) before
  `capped` applies offsets. `apply_move` books what a lender's regrow
  did not get back as its loan to the pool. `show_offsets` publishes
  `cache_elastic_offset_bytes{cache,role}` after each tick, relief and
  reload. A cache filled ahead of its reads (`decide::spared` or
  `Churn::prewarmed`) neither lends nor decays. The ledger is in memory
  only. The simulations in `governor/tests.rs` run the real tick over
  planned rows (`real_tick_with` / `real_tick_ruled`: `grant::plan`,
  `keep_ledger`, the lifting, the valve's ceilings and restore,
  `tick_target` with the ledger, `run_elastic` applying under the tick's
  rules, then the floors and `ledger_holds` checked), and `relief`
  itself. `record_elastic` keeps the proposal for
  `/admin/cache-plan` (`governor.elastic`, with the loans and offsets;
  `governor.elastic_mode` is the setting now), sets
  `cache_elastic_proposed_bytes{cache,role}` and counts
  `cache_elastic_moves_total{cache,role,mode}` (report: a recurring move
  once; applied: each, logged with its reason; the valve's `give_back`).
  The valve comes first: no proposal while it is over the total or holds
  a ceiling.
  Keep floors (#1314 C2): `keep_of(row)` is the least elastic memory
  leaves a cache, the largest of `FIXED_KEEP_BYTES` (64 MiB: meta-tile,
  rendered, vector-tile), a demand cache's demand or a floor demand, and
  the keep its engines publish (`Row::keep`, `Keep::floor(quiet_for)`:
  the quiet floor once `Row::quiet_for` reaches `QUIET_FOR`). It is in
  `Elastic::floor` (lending, decay, both reclaim tiers), in
  `bound_ledger`'s floor as far as the grant reaches, and in
  `take_back`'s target. The valve's 90 % relief is the one deliberate
  exception to "keep floors are never taken": it keeps the plan's floors
  only, because process safety comes first.
  Tier 2 (`MoveKind::ReclaimPrewarmed`): with no borrower left to take
  from and no free headroom in the pool (or while borrowing is held off),
  a reclaimer takes from an idle `Elastic::ahead` cache (prewarmed or a
  demand filled ahead) above its floor, at 1 ×: the only move that takes
  from a cache filled ahead of its reads. A reclaimer makes one move a
  tick, a return or recall included. A reclaimer takes back only what it
  lent (`room` ≤ `-offset`, every tier): a cache below its grant only by
  the tick's dead band takes nothing, or its next target, grant plus the
  offset the move booked, would end above its grant (#1475 review).
  Recall (`MoveKind::Recall`, before returns): an `ahead` cache no longer
  idle takes back its largest loan to a cache
  (`Ledger::largest_loan_to_a_cache`, `Elastic::recall`) at the restore's
  pace with no ghost gate, its borrower shedding as much down to its
  floor; booked as an ordinary move, it repays that loan. Roles: `return`
  and `repay`. A borrower that decays releases what it
  borrowed first (`Ledger::release_part` in `apply_move`), its lenders'
  share becoming their pool loans, which `MoveKind::Return` brings back. `decays` stays false
  for a prewarmed cache: its keep floor is a first view's, smaller than
  its pre-warm, and GRIB's pre-warm budget is a share of the message
  cache's capacity. `/admin/cache-plan` rows carry `keep_bytes`, `keep`
  and `quiet_secs`; the weighed caches `keep_bytes` and `ahead`.
- `memory_plan.rs` (#1312) fits every row to the memory total in
  `cache_plan::log`, so at boot, after every accepted reload and on a
  recovery reload: `ds_cache::plan::grant::plan` over the snapshot rows,
  the accepted `[memory] total_mb` (`AcceptedLoad::memory_total_mb`) and
  the facts `memory_plan::read_at_boot` reads once (`main` calls it before
  the first load, so `MemAvailable` is what boot leaves). The last report
  is a process-wide static that `/admin/cache-plan` (`planned_bytes`,
  `plan`) and the `/metrics` plan gauges read.
- `[memory] mode` (`AcceptedLoad::memory_mode`): `report`, the default,
  applies nothing; `auto` makes `memory_plan::replan` fit two plans
  (`report_for`): `ideal`, as `report` shows it, and `plan`, with each
  cache's `grant::Least` from its row (what `bounded` keeps of a warm
  cache's bytes, and `Resize::least`, where a shrink stops in place). The
  planner never grants below `least`, and splits by how long a hold lasts
  (`grant::plan`): an in-place hold (`Least::in_place`, lasting as long
  as the cache is built that way; a restart rebuilds the same one, only a
  pinned smaller size builds it small) counts as a pin, and the full cut
  order runs around it, budgets toward 128/64 MiB and demand caches last,
  so the plan fits where it can; a warm hold, which passes, makes the
  traffic-driven and working-set caches give way but keeps budgets and
  demand caches at the in-place-only plan's grants, the rest being the
  shortfall. `apply` then resizes each unpinned row to
  `plan` through `ds_cache::plan::apply` (shrinks first), clears an
  unreachable cache that holds entries (`plan::clear`: never through 0,
  which resets the hot share and the ghost ring), and leaves unreachable
  empty caches and budgets alone. `unapplied` sums the capacity above
  `ideal`: `memory_plan_unapplied_bytes`, the Plan not yet applied panel.
  `report` after `auto` gives each plan-sized entry its configured size
  back (`restore`, which keeps the mark when it stops short).
  `cache_plan::log` snapshots again after an apply, so the block lists the
  new sizes, then logs `changes_block` (old → new per entry).
- The plan reads an unpinned entry at its configured size
  (`Row::configured_bytes`), never at the size it applied, or rule 6 and
  the 8× ceiling would ratchet on every reload. Every server registration
  says that size (`plan::register_sized`, `ByteBoundedCache::register_sized`,
  the render caches' `register(source, configured_mb)`) from the accepted
  config; process-wide statics, registered once at build, take their
  capacity then. A row whose capacity is the plan's reads source
  `plan:auto` (`Row::source`). The snapshot reads the mark without
  locking out a resize: a capacity anything else changed, or a resize in
  progress, reads without it.
- The GRIB grid and message caches' `least` is where their hot share
  still holds a 0.1° fill (`ds_cache::holding_floor`): about their build
  size, so a default 256 MiB one never shrinks in place; pinning a smaller
  key rebuilds it. The point-index cache has hooks too, so a removed pin
  goes back to its default through the plan.
- An `MC_…` variable that is not a whole number pins its cache at its
  default (`plan::env_size`), and `cache_plan::unparsable_env` warns from
  the plan log. A collection key is `Option<CacheSize>`: set, even to its
  default, it is the source (`cache_plan::key_source`); `{ min, max }` is
  `SizeSource::Bounds`, not a pin, and the plan clamps every size of it.
- `[memory.caches]` (#1313, `memory_caches.rs`): `CacheSettings::of`
  rejects an unknown key (boot exits, reload is `ConfigRead`);
  `memory_caches::apply` hands the values to `ds_cache::plan::keys::set`
  in `main` BEFORE `load_collections` (a static built later reads its key
  in `env_size`, so it is built at that size) and in `apply_load` after
  the staged resizes, before `cache_plan::log` (a built static is resized
  in place, with its registry source and configured size moved).
  `plans_sizes` (auto with a total) leaves a range or an unset key to the
  plan, marking the capacity the plan's; a pin, and everything in report
  mode, is applied there. A key-set entry stays key-managed (`keyed`), so
  report mode gives it its size back whatever auto left it at.
  `AcceptedLoad::plans_sizes` is the ONE gate for `PlanSized`,
  `EngineReuse::plan_sized` and `memory_caches::apply`; `memory_plan::apply`
  applies on the same condition. A reload `stage`s the keys before
  `load_collections` (a guard, `memory_caches::Staged`, unstages them when
  `apply_load` returns or unwinds: a rejected reload changes no size or
  value). `keys::pending_bytes` answers an engine that checks a
  process-wide size while built (the station grid) from `keys::decide`,
  the same decision `keys::set` then applies, with the staged values and
  mode and the entry's keyed/planned state: never a second rule. Its one
  limit: where `set` leaves a size to the plan (`auto`), it answers the
  capacity now clamped into a range, since the grant is known only once
  the plan is fitted. A live station grid the staged sizes no longer hold
  (`StationGridEngine::fits_the_load`, its constructor's check) is
  dropped from the reuse pool and rebuilt; the others are reused. A new
  engine with a build-time size check reads it through `pending_bytes`
  the same way, and only for engines that exist: building a static to ask
  enters it in the plan. The
  render caches are not statics: `RenderCacheSizes::of` resolves
  `[memory.caches]` > `[server]` alias > `[wms]` > default (vector_tile:
  > constant), stored on `AcceptedLoad`, reused/resized as before.
  `log_warnings`: a size set in two places, once per config read; a
  deprecated variable, once per process. `watcher::tests::build_state`
  mirrors `main`; a test that sets keys runs in a child process (the
  statics are process-wide), as
  `memory_caches_size_the_process_wide_caches_and_a_reload_resizes_them_in_place`.
- A cache off by default (`[grib] message_cache_mb` unset) plans
  `Reason::Off`, 0, and counts nothing.
- `memory_plan::unreachable` treats a Collection- or Source-scoped entry
  whose id the config no longer has as unreachable; `cache_plan::snapshot`
  drops those rows already, so this only guards other callers.
- A new resizable cache: register it with `Resize` hooks, or the plan can
  only report it. A cache the reload path resizes needs the auto
  exception too (`PlanSized`, `plan_kept_*`).
- Detection (`memory_plan/detect.rs`) reads `/proc` and `/sys` under a
  root, so its tests build fixture trees and run on any OS; without
  `<root>/proc/meminfo`, macOS asks `sysctlbyname` and Windows
  `GlobalMemoryStatusEx`.
- `memory_plan::unreachable` decides rule 2 (0 for a cache no collection
  can reach) from the accepted collections: a new cache or budget that some
  configs cannot reach needs an arm there, and a class in
  `ds_cache::plan::grant::class`, or it plans as `fixed`.
  `STORE_FAMILIES` is the dashboard's "stores" list (Memory outside
  caches, three queries) and the Store memory panel's: change them
  together (`staged_icechunk_bytes_are_reserved_with_the_stores` checks
  the first). `zarr_icechunk_staged_bytes` is one: ranges fetched ahead
  and held outside the payload cache.
- Without `ADMIN_TOKEN` every admin route answers 403 (`require_admin_token`).
  With it, a missing or wrong token is 401 and spends
  `ServerState::admin_failures`, api-mcp's `RateLimiter` at
  `FAILED_AUTH_PER_MIN` (60) a minute for all admin routes together; past it
  the answer is 429 with `Retry-After` (#1609). The bucket is read only
  after a failed comparison, never before it, or a stranger could lock the
  operator out. `admin_auth_failures_total{outcome}` counts both. A token in
  `[server] admin_token` logs a WARN at load recommending the variable.
  An empty or whitespace-only token, from the variable or `[server]
  admin_token`, counts as none: `resolve_admin_token` warns and skips it,
  and the guard refuses it again.
- `metrics_handler` takes the budgets' high-water marks after
  `refresh_metrics` (`update_budget_peaks`); the plan endpoint and log block
  do not, or a burst would vanish before the next scrape (#1307).
- `apply_load` calls `prune_collection_series` with the config ids a reload
  removed, after the engine lists are swapped and under the scrape's
  counter-state lock, so no scrape re-creates the series; their counter
  state goes too.
- `storage_retryable_responses_total{collection,host,status}` (#1336) is fed
  from ds-storage's process-wide counts (`ds_storage::retryable_responses`),
  not from an engine list: the scrape exports only ids in `last_collections`
  (plus `collection=""`, stores no engine named), so a removed collection's
  in-flight request cannot re-create its series, and `prune_collection_series`
  also calls `ds_storage::forget_retryable_responses`. Each series follows the
  cumulative count (`inc_by(count - series.get())`) under the counter-state lock.
  `storage_failovers_total{collection,store,fallback,reason}` (#1560) is fed and
  pruned the same way, from `ds_storage::failovers`, and so is
  `storage_listings_refused_total{collection,store,limit}` (#1613), from
  `ds_storage::refused_listings`.
- `process_start_time_seconds` comes from `admin::record_process_start`,
  the first call in `main`.
- Churn families (#1308) come from `ChurnMetricSet`, a field of
  `CacheMetricSet` and `CollectionCacheMetricSet`, registered
  `per_collection` so reload pruning covers them.
  `CollectionCacheMetricSet::new(prefix, display, with_entries, with_bypass)`:
  only the grid cache has `grid_cache_bypass_total`. A cache without a ghost
  ring has no `*_ghost_hits_total` series. A new churn family goes in
  `CHURN_PARTS`/`CHURN_FAMILIES` in `scripts/check_grafana_dashboard.py`.

## Health: status, data age and poll age (#1007)

- `/health` is public (#586): a `failed` entry's `error` is
  `admin::load_error_class` of the load error, which itself is in the log and
  the authenticated reload's answer. Any other status's reason is shown as
  it is, so an engine never puts an error's text in one.
- `/health` lists every configured collection from the first request:
  `loading` until the startup load builds it (#317), then `ready`,
  `degraded` or `failed`, and the overall `status` is `loading` while any
  is. It answers 200 while collections load, so a container health check
  (`curl -f /health`) passes during a long boot, and 503 only once none is
  loading and every collection failed. `/health?loaded` (or `loaded=true`)
  also answers 503 while collections load, within the readiness grace
  (`[server] startup_readiness_grace_secs`, above): the readiness check.
  Other parameters are ignored, as they always were. `collections_loading`
  counts the `loading` entries; `CollectionsLoading` alerts when it stays
  above 0 for 15 minutes, and `collections_failed` never counts them.
- `/health` `data_age_secs` and the `/metrics` gauge
  `collection_data_age_seconds{collection}` are one number from one source,
  `admin::collection_data_ages`: now minus the newest data the collection
  serves, in whole seconds. GeoTIFF: the newest catalog timestep. QueryData:
  the newest run's origin time, the header's reference time that keys the
  run and is its instance id. An analysis file's origin time is its analysis
  time, and a forecast's newest valid time lies in the future. BUFR: the
  newest report. Satellite: the newest scan start. NetCDF: the newest run's
  reference time, or the newest valid time of files without runs. Nowcast:
  the latest generation's anchor frame. PVOL (#193): each radar site
  collection `{base}-{nod}` that has a Ready health entry, from its newest
  volume; the base id, the site inventory, has none. Other engines report
  none. Negative when the newest data lies in the future.
- Never the time since a poll. A stalled feeder leaves its files in place,
  every poll still finds them, and a poll-stamped age stayed near the poll
  interval while the served latest got minutes older. An engine gaining a
  data age gets a `newest_time()` (the timestamp its age is measured from)
  and an `expected_interval()` over the same timeline
  (`ds_core::health::expected_interval`), a line in `admin.rs`'s
  `data_timeline!` and `data_timelines`, and its type in
  `ds_core::config::DATA_AGE_ENGINES`; `/health`, the gauges and the
  delivery delay follow. One the alerts must leave out reports
  `alerting: false` instead, from outside the timelines, and stays out of
  `DATA_AGE_ENGINES`, as PVOL does (next bullet).
- **Radar sites never alert (#193).** Another service runs the radars and
  takes them down for maintenance, so `admin::radar_site_ages` adds each
  radar site's `DataAge` with `alerting: false`, aged at
  `collection_data_ages`' one `now`. It is no `DataTimeline`, so a site has
  no delivery delay. Its age, has-data and interval series live in
  `DATA_AGE_UNALERTED`, labelled `collection` and `alerting="false"`, and
  every age, interval and has-data selector of `CollectionStale` and
  `CollectionEmpty` has `alerting!="false"`. The series of one site keep one
  label set, so the rule's joins still match; every other collection's
  series have `collection` alone. The registry refuses a second family of
  one name with other labels, so an unchecked collector (`UnalertedDataAge`,
  no descriptors) hands them to the gather, which merges families by name;
  its help strings are the registered families'. `odim-volume` is not in
  `DATA_AGE_ENGINES`, which gates only the `expected_interval` key: an
  interval override has no use without the alert.
- `poll_age_secs` (GeoTIFF, QueryData): time since the engine loaded or a
  poll last found data. It grows while the source is unreachable, empty or
  unloadable, the old data kept. Both growing: the source fails. Only
  `data_age_secs` growing: the feeder delivers nothing new.
- The gauges are set each scrape by `refresh_data_age_gauge`.
  `collection_data_ages` lists every collection of those engines, with no age
  while it holds none: never loaded, or all of it aged out. Such a collection
  has no `collection_data_age_seconds` series and `collection_has_data` 0;
  the others have 1 (#1055). A reloaded-away collection loses both series;
  only those are removed, never the family.
- `collection_expected_interval_seconds` (#1375) is the spacing of the
  timeline the age is measured on: `ds_core::health::expected_interval`,
  the median of the newest five gaps (the larger middle one of an even
  count), or the collection's `expected_interval` (`DATA_AGE_ENGINES` only).
  Below two timesteps without one it has no series, and `CollectionStale`
  never fires for the collection. Same lifecycle as the age series, in the
  same `REPORTED` lock.
- `collection_expected_delay_seconds` (#1389) is how late the data
  arrives; `CollectionStale` adds its lower quartile over the past day to
  its threshold, so a feed that falls behind and keeps delivering cannot
  teach the median its new delay and go quiet (it alerts for about 18
  hours), a backlog cannot loosen the next stop's threshold, and, unlike
  the day's minimum, a spell of prompt deliveries shorter than about 6
  hours does not make the next day stricter. The quartile is of the series
  merged across instances, `quantile_over_time(0.25, max by (job,
  collection) (…)[1d:5m])`, joined `on (job, collection) group_left ()`:
  a pod restarting under a new `instance` keeps the history, replicas
  share one delay, and a pod restarted while its feed is behind cannot
  learn the late delay from its own short history (a max of per-instance
  quartiles would). The gauge comes from
  `delivery_delay::DeliveryDelays`, one engine-agnostic tracker on
  `ServerState`. The age is read per scrape; the tracker reads the same
  `DataTimeline::newest` on its own 10 s tick on the poll runtime
  (`admin::delivery_delay_loop`, stopped by `recovery_shutdown`), so a
  delay is the first tick that saw a newer timestep minus its timestamp,
  exact to the tick, the engine's poll interval included as in the age,
  whatever the scrape interval. A scrape reads only the medians the tick
  published (an `ArcSwap`). The gauge is the median of the newest 24
  arrivals (`WINDOW`, the larger middle of an even count). What an engine
  holds the first time it is seen with data is a baseline, never a delay:
  at boot, for an engine that loads in its first poll, and for an engine a
  reload rebuilt (identity is the engine `Arc`, held weakly). A rebuilt
  engine keeps its collection's delays; a removed collection loses them.
  Only a timestep newer than any its engine held is an arrival, so a
  timestep that leaves and comes back adds nothing. No series until the
  first arrival; same `REPORTED` lifecycle as the interval.
- Alert rules live in `docker/prometheus/rules/meteocore.yml`, with a
  promtool unit test per alert in `meteocore.test.yml` (CI job `rules`).
  The chart ships the same file through its `rules/` symlink as a
  PrometheusRule, replacing `job="meteocore"`: every selector names that
  job. Renaming or relabelling a family a rule reads needs the rule and its
  test changed in the same PR.
- WMS GetMap's red error tile (HTTP 200, #280) carries an `api_wms::ErrorTile`;
  `metrics_middleware` counts it as `wms_error_tiles_total{collection,reason}`
  and `prune_render_duration` drops a removed WMS collection's series.
  The `WmsErrorTiles` alert counts only `reason=~"storage|internal"`, the
  class-`Internal` errors (#1476). `not_found` and `invalid_request` are
  mostly a client's request; an engine may report a data fault with them
  too (a GeoTIFF source over its pixel cap), which `WmsRefusedTiles`
  counts: over half of a collection's GetMaps, at least one a minute, for
  an hour (#1506). The reason is `DataServerError::failure_reason` in
  ds-core, from the error's class (#1484). A new reason goes there, in the
  rule whose side it is on (`WmsErrorTiles` server-side, `WmsRefusedTiles`
  client-side), its test and that rule's dashboard ratio panel.

## Operational notes

- Right after a deploy a collection still loading answers 404, and
  `/health` lists it `loading` (#317): each is served once built. Not a code
  bug (#247).
- Engine poll loops are spawned on `poll_runtime()` at boot and on reload
  (`admin.rs`), with `shutdown()` called on the old engines at reload.
  `poll_loops::spawn` is the one way to spawn one: it takes an engine that
  implements `ds_poll::PollLoop` and runs it under `ds_poll::supervise`.
  When adding an engine with a poll loop, wire ALL FOUR places:
  `publish_engines!` in `admin::publish_load` (boot), `rotate_poll_loops!` in `admin.rs`,
  `collect!` in `poll_loops::degrade_panicking` (`/health`),
  and the graceful-shutdown lists at the end of `main` (`signal_shutdown!`, or `flush_state!` for an engine whose `shutdown()` flushes state) (bug #442 was a
  missing boot-path spawn for `cap_engines`; the shutdown block had also
  silently skipped cap, postgis and nowcast). An engine whose push-fed
  state must survive its collection's rebuild implements
  `take_over(&self, predecessor: &Self)` and is rotated with
  `rotate_poll_loops!(<field>, take_over)`, as CAP and BUFR are (#1036).
- A panic in a poll loop ends that run of it only: `ds_poll::supervise` logs
  it at ERROR with the collection and the panic's message, counts it in
  `poll_loop_panics_total{collection}` and starts the loop again on the same
  engine after 5 s, doubling with each panic in a row up to 5 minutes.
  A bare spawn ended the collection's polling for good, as a reload reuses
  the engine of an unchanged collection. The count of panics in a row lives
  in the engine's `Shutdown` (`consecutive_panics`) and goes back to 0 once
  a restarted loop has run for two poll intervals and ten minutes; while it
  is above 0, `effective_health` lists every collection the engine serves,
  level collections and radar sites included, `degraded`. The load snapshot
  never holds it, so no reload guard or recovery pass counts it. `/health`
  is public: its reason names the count, never the message. The catch needs
  `panic = "unwind"`, the default: set no other in a profile. Panics in a
  `spawn_blocking` or pool task a poll starts reach the engine as errors,
  not the supervisor.

- Raster memory admission uses the process-wide `ds_executor::budget::RENDER_MEMORY`,
  configured by `[memory.caches] render_budget` (default 1024 MiB; a reload resizes it in place).
  It deliberately survives reloads so old and new render tasks share one limit.
  The 32-byte/output-pixel estimate covers output buffers/scratch, not source
  decoding or resident caches. An RGB composite render adds 16 bytes per
  output pixel for each band past the first (`acquire_raster_planes`). A WMS
  GetMap of several layers adds 4 bytes per output pixel for the image of
  the layers below, once (`acquire_layered_raster`). At the
  default, the 8000×8000 format limit exceeds the memory budget and returns
  503; operators can raise the budget explicitly.
  Temporary memory exhaustion queues within the same deadline instead of failing
  immediately. Memory waiters consume queue capacity, not CPU slots.

- Preview temporal manifests may include `temporal_extent.default` from
  `MapEngine::default_time()`. The slider selects it rather than the last
  value; preview time-window filtering must preserve that default (CAP's
  active-now view can precede future warning boundaries).
- A parameter with its own time axis (`MapEngine::parameter_times`, e.g. a
  lagging satellite product) carries `parameters[].temporal_extent`, windowed
  the same way. The slider re-binds to it on a parameter switch, keeping the
  viewed instant or the new axis's nearest — the collection axis is the
  union, and scrubbing a lagging parameter across it would request instants
  it doesn't have.
- `styles[]` comes from `ds_render::collection_style_offers`, as the Maps
  and Tiles lists do (#567). A style only some parameter layers offer (the
  built-in `contours`) carries `parameters`: the SPA lists it while one of
  them is selected, and falls back to the parameter's first style on a
  switch away. It is never the raster descriptor's `default_style`.
- RGB composites (`MapEngine::composites`, #819) join `parameters[]` with
  `"composite": true`, an empty unit and their own `temporal_extent`. The SPA
  requests them on the unstyled tile route: a composite has only the
  `default` style.
- The manifest describes what is served, never the configured `apis`
  (#1134): an entry's `apis` are the registries holding its engine (a radar
  network's base id lists every API but serves Features only; its sites
  inherit `features` and serve everything else), `page_url` is its HTML
  page (shared root, else EDR; none for WMS only), and
  `parameters[].default` marks `raster_info().parameter`, which Maps and
  WMS render without `parameter-name` (QueryData names it by the full
  descriptor, its entry's title). The parameter list stays
  alphabetical; the SPA opens on the marked entry. An entry without a
  `tiles` block gets no layer switch, only "No map layer" and that link.
- An entry with no `tiles` block that EDR serves (#414) lists EDR's
  parameters (`get_parameter_descriptions`, same `{name, title, unit}`
  shape, a parameter's own `get_parameter_available_times` as its
  `temporal_extent`, no `default`), and `edr.position_url` when the engine
  advertises `position`. With that URL the SPA gives the entry a switch: it
  outlines the extent, and a map click runs the position query (path on the
  page's origin, longitude wrapped into [-180, 180], `parameter-name` the
  selected one, `datetime` the slider's) into a popup; one such entry is on
  at a time, and vector popups wait while it is. Without one the parameters
  are a folded list. Entries with raster tiles keep the map engine's list;
  vector-only entries list none.
- First enabling a preview collection fits its extent without animation,
  before setting its layers visible. Keep that order: a visible source during
  the initial flight requests intermediate zoom levels and can exhaust cold
  Icechunk read admission. Re-enabling preserves the current view; the explicit
  "Zoom to extent" action remains animated.
- `GET /robots.txt` (`src/robots.rs`) lets crawlers reach the landing pages,
  `/api`, `/conformance`, the collection lists and each collection's page, at
  `/` and under `/edr`, and nothing below a collection or anywhere else. A new crawlable root or
  catalog needs its rules there; the tests check each path with Google's
  matcher (the `robotstxt` crate).

## Engine state store (`[server] state_dir`, #1000, #1002)

Engines that accumulate state from a push feed snapshot it into the
server's state store and restore it when the collection is built: the WIS2
CAP accumulator under `<collection id>.cap` (see
`crates/engine-cap/CLAUDE.md`) and the WIS2 BUFR report store under
`<collection id>.bufr` (gzip-compressed JSON, ~7.7 MB for a global 270k-
report store; see `crates/engine-bufr/CLAUDE.md`). A GRIB source keeps its
catalog's index files under `<collection id>.grib` (#1559, ~1.2 MB for
three IFS runs), written by its poll loop and flushed at shutdown, so a
restart fetches no index file it lists unchanged (see
`crates/engine-grib/CLAUDE.md`). A remote NetCDF collection keeps its
layout and open files under `<collection id>.netcdf` (a few KB per MEPS
run), written and flushed the same way, and serves them at build without a
request (see "Across a restart" in `crates/engine-netcdf/CLAUDE.md`). Other
file-fed collections re-read their
source and ignore the store. The plumbing is `ds_core::state` (std only):

- `StateStore`, the object-safe backend trait: `load(key)`, `save(key,
  bytes)` (an atomic whole-blob replace), `describe(key)` for log lines.
  Engines receive an `Option<Arc<dyn StateStore>>` and form their key with
  `state::collection_key(id, kind)` = `<collection id>.<kind>` (`cap`,
  `bufr`, `grib`, `netcdf`); they never see a path. **Snapshots are whole blobs per
  collection key**: loaded once at build, rewritten whole, never appended
  to or patched — a backend needs nothing beyond get/set of one value.
- `FileStateStore`, the only backend: `<state_dir>/<escaped key>.state`
  (key bytes outside `[A-Za-z0-9_-]` percent-encoded, a leading `.`
  too, so no key escapes the directory or hides a file), saved through a
  temp file in the same directory + fsync + rename + directory fsync.
  `prepare()` creates the directory and sweeps temps a crash left behind
  (older than an hour) at boot.
- `StateWriter`, the write policy, backend-independent: write when the
  engine's revision moved, at most every `min_interval` (CAP and BUFR:
  5 min); rewrite an unchanged state every `refresh_interval` (both: a
  quarter of `warmup`, 5 min–1 h) so the snapshot's own timestamp says when
  the server was last alive; always write when forced (the shutdown flush);
  report failures at most every `warn_interval` (15 min).
  `WritePolicy::for_warmup(warmup)` is that timing (`WRITE_INTERVAL`,
  `REFRESH_CAP`, `WARN_INTERVAL`; `state::hours_minutes` for log lines):
  a new warm-up engine (#1023) uses it, never a copy.
- **Adding a backend** (Redis, …): implement `StateStore` and select it in
  `admin::init_state_store` by a NEW `[server]` key (e.g. a backend name
  plus its URL), keeping `state_dir` as the file backend. Engines and the
  write policy do not change. The backend must keep `save` atomic per key
  and must not be shared by two servers that serve the same collection ids.

Wiring:

- `state_dir` is resolved against the config file's directory
  (`ServerSettings::state_dir_path`); `admin::init_state_store` builds the
  store in `main` BEFORE the first `load_collections` (engines restore while
  being built); it creates the directory and only WARNs when it cannot.
  Engines get it through `admin::state_store()` — a process-global
  `OnceLock`, like the render slots, so the 20-odd `load_collections`
  callers need no new argument and tests (which never set it) run without
  persistence.
- A reload re-reads the key but cannot replace the store: a changed value
  logs `state_dir_reload_warning` ("restart to apply"). An unchanged
  collection keeps its live engine and state.
- **A rebuilt WIS2 collection takes over in memory (#1036).** The new
  engine is built while the old one still receives, so its build-time
  restore is only the last periodic snapshot. Once the reload is accepted,
  `rotate_poll_loops!(cap_engines, take_over)` (and `bufr_engines`) first
  shuts down every replaced engine: its `shutdown()` ends its ingest under
  the ingest lock, then flushes. Only then does the new engine of the same
  id get `take_over(&replaced)`, which copies the replaced engine's state
  and applies the new config as a restore does, before its poll loop is
  spawned and before the registry swap, so the swap serves the whole set.
  The new engine's next write replaces the flush. Keep that order: a
  take-over before the shutdown misses what arrives in between, and one
  after the spawn would replace a store the new pipeline already fills.
  A rejected reload returns before the rotation: nothing is shut down or
  taken over. The new engine is a new broker session, so what is
  published between the shutdown and its subscription is missed, as on a
  restart. No state store is needed for any of this.
- Graceful shutdown: at the end of `main`, `flush_state!` runs each CAP,
  BUFR, GRIB and NetCDF engine's `shutdown()` concurrently on the blocking pool (each
  flushes its own key, so the slowest flush, not the sum, sets the stop
  time) while `signal_shutdown!` stops the other engines; then it waits
  for every flush, bounded only by the container's stop timeout. Each
  flush logs its duration and size at INFO. A redeploy loses nothing and
  the snapshot records when the server went down; a crash, or a flush the
  stop timeout kills, loses at most the last five minutes (the previous
  snapshot stays). A large BUFR store takes seconds to encode: size
  `stop_grace_period` / `docker stop -t` from that INFO line (#1043). A
  GRIB catalog takes about 40 ms for three IFS runs, and its flush never
  waits for a scan in progress: it writes the catalog last published.
- Deployment: the directory needs a writable mount (the image's `/data` is
  the config mount, often read-only). The image creates
  `/var/lib/meteocore` owned by its non-root `dataserver` user, so a named
  volume mounted there is writable as is; a bind mount needs a host
  directory that user can write. Unwritable ⇒ every write fails with a
  WARN at most every 15 min and the server serves on, exactly as without
  persistence. A removed collection's snapshot stays on disk; delete it by
  hand. Never point two replicas at one `state_dir`.
- In the server's unit tests the state store is process-global: a test
  that needs it runs in a child process
  (`state_dir_reaches_the_engines_that_snapshot`, which covers CAP, BUFR,
  GRIB and NetCDF).

## Remote radar startup recovery (#190)

Remote COMP/PVOL sources whose startup scan fails keep `failed` health (503
when every collection failed) but no longer require a manual reload to recover.
A serialized background task, whose passes wait for the startup load to
settle, retries after 30 seconds, backing off to five
minutes while failures persist. PVOL sites a poll adds are registered by the
same loop, local or remote (PVOL site registration below). Rebuilding
registration also retries failed dependent nowcasts. Healthy engines, static
CSV/GeoJSON snapshots and warm render caches are reused; ordinary explicit
reloads still rebuild static sources as before.

Recovery uses the last accepted collections, palettes and server routing
settings, including startup CLI filters. It never rereads config/palette files;
an explicit reload or enabled watcher remains the configuration control plane.
The task shares the reload mutex and ds-poll shutdown handle lifecycle. Source
configuration errors remain visible and logged; remote failures may include
permanent endpoint/bucket mistakes, so repeated failed health needs operator
attention. The all-failed startup exception requires every configured collection to be
remote radar; mixed local/remote failures still exit. Local missing files and structurally missing source config retain
startup fail-fast behavior. Runtime scan errors still retain the good catalog.

## NetCDF layer registration (#1067)

A NetCDF collection's layers are its files' variables. `NetcdfEngine::new`
scans its directory once, as engine-grib does, so they and their styles
exist at load; a collection whose directory was empty or unreadable then
loads with none. `LoadResult::netcdf_parameters` records the parameters each
collection's styles were resolved for; the recovery loop's
`netcdf_registration_changed`, like `grib_registration_changed`, registers
the collection again (accepted config, engine reused) once they differ,
within 30 s of the poll that reads its first files, and `apply_load` evicts
that collection's rendered and meta-tile entries, drawn meanwhile with the
collection's style. The layout is fixed for an engine's life, so this
happens at most once per engine.

## PVOL site registration (#1462)

A PVOL source registers a collection per radar site its catalog holds when
it loads (`{base}-{nod}`). `LoadResult::pvol_sites` records each source's
sites with the label and quantities each was registered with, a site whose
id collides with another collection included, so it is not retried every
pass. The recovery loop's `pvol_registration_changed` registers the source
again (accepted config, engine and caches reused) once a live engine's
`sites()` holds a site missing there: within 30 s of the poll that finds it,
or the loop's back-off while a remote radar source keeps failing. Local and
remote alike: a local drop directory that is empty at a restart is
`Degraded`, its poll keeps scanning, and its sites appear without a reload.
`has_pending_radar` and local fail-fast are unchanged: a missing local
`data_path` still fails the load and is never retried.

Only an added site counts, and a recovery pass drops none, or an
outage would remove collections one by one at whatever pass came next.
The one exception is opt-in, `[odim] forget_sites_after` (#1619):
`sites_to_forget` names the registered sites absent that long from a source
that goes on delivering (`crates/engine-odim/CLAUDE.md`). They start a pass
that neither keeps them nor lists them as absent, so they leave every API
and `/health`; one that returns is registered again.

The pass hands the live `pvol_sites` to `load_collections`
(`EngineReuse::pvol_sites`), which registers a reused source's sites that
left the catalog again with their recorded label and quantities, so titles
and layer styles stay. An explicit reload or the watcher hands none over:
it registers what the catalog holds and lists a vanished site `Degraded`,
as before, and the loop registers the site again once it returns.

A site the catalog does not hold is `Degraded` in `/health` with one
message, `RADAR_SITE_ABSENT`, on every path (#1511):

- Kept, with or without a pass: `effective_health` demotes its `Ready`
  entry live, from the engine's `sites()` and `pvol_sites`, and it is
  `Ready` again as soon as a poll finds its volumes, with no pass.
- Dropped by an explicit reload: `apply_load` lists it with the same
  entry, `absent_radar_site`. Recovery passes carry that entry until one
  serves the site again; the next explicit reload drops it.
- The load snapshot keeps a kept site `Ready`, so the zero-`Ready` reload
  guard never counts it. The loop's back-off (`RecoveryOutcome::Pending`)
  skips absent-site entries (`is_absent_radar_site`): a poll brings the
  site back, and backing off would only delay the next site's pass.
  `has_pending_radar` matches configured source ids only, so the site
  starts no pass.
- No alert changes: none reads `collections_degraded`, radar sites'
  series are `alerting="false"`, and the site stays out of
  `collections_failed`.

Until its volumes return, a kept site serves this, pinned by
`a_kept_site_serves_one_layer_until_its_volumes_return`:

- WMS: one layer named after the site, with the default style only, no
  bounding box, no dimensions and no quantity children (`…/DBZH`,
  `…/CELLS`).
- An empty map (#1516): WMS GetMap of the site or of a quantity child's
  name, CELLS included, Maps maps and Tiles map tiles answer HTTP 200 with
  the empty image of a view without data (`x-cache: EMPTY`), at a `TIME` or
  `datetime` or without one. The response is never `immutable`:
  `public, max-age=60, must-revalidate`.
- How the caches stay safe: the site view resolves every time to `None`,
  the one key its empty map is drawn under, and no volume draws under it.
  So a volume that comes back at a time asked for meanwhile, a backfill,
  draws, through the meta-tiles of a projected GetMap too. A request keyed
  while the site was kept that renders after its volumes came back is a
  503 with `Retry-After: 1`, never their map under the kept key, which the
  next outage would serve as current; the retry draws them.
- Known limitation: an `ELEVATION` or `elevation` is still refused, as on
  any layer without that dimension. A Maps map without `bbox` is a 404,
  the site having no extent to draw.
- No alert fires: its maps draw no error tile, and only that race answers
  a 5xx.
- EDR: its metadata and an empty `/locations`; `position` and
  `/locations/{nod}` are 404.
- `collection_has_data` 0.

Its quantity layers, their time dimension and its data come back with its
volumes. WMS GetCapabilities shows either change within its cache window,
`api_wms::CAPABILITIES_TTL` (5 s, #1482); the test builds it per request
(`router_with_capabilities_ttl`, zero).

## GRIB level collections

A GRIB config with `level_types` expands into present/enabled `-single`,
`-pressure`, `-model` collections. Keep only the source owner in `grib_engines`
and `engine_handles`; cheap views share its poll loop/cache. Views inherit APIs,
styles and collection metadata. Config validation reserves derived IDs even
before data arrives. The background recovery loop also compares GRIB family
registration with the live catalog, reusing accepted config and warm engines
when new families appear. Reload eviction already covers `{base}-*` IDs.

## Allocator (jemalloc, #1310)

- `main` is a plain `fn`: it parses the CLI, starts tracing and calls
  `jemalloc::configure` (`src/jemalloc.rs`) before it builds the request
  runtime. Process-wide allocator settings go there, before any runtime
  starts, not in `serve()`.
- Background threads are turned on by a runtime `mallctl` write, never a
  build-time `malloc_conf`: `background_thread:true` compiled in makes
  jemalloc fail to initialise on macOS, which has no background threads.
  There the write fails with ENOENT, logged at INFO; any other failure is a
  WARN.
- jemalloc's symbols are prefixed, so it reads `_RJEM_MALLOC_CONF`, never
  `MALLOC_CONF`; a `background_thread` set there wins over the server's.
- `jemalloc_retained_bytes` is address space, not memory: keep it off any
  panel plotted against RSS.

## Container contract (Helm chart, #1365)

`charts/meteocore` runs the image as it is. A change to any of these needs
the chart, its README and `.github/workflows/helm.yml` changed in the same
PR:

- **Command:** the image has no ENTRYPOINT, so the chart sets
  `command: ["dataserver"]` and passes `--config /data/config.toml --host
  0.0.0.0 --port <containerPort>`.
- **User:** uid and gid 999, from `useradd -r` in the Dockerfile; the chart
  pins `runAsUser`, `runAsGroup` and `fsGroup` to 999. The root filesystem
  is read-only: the server may write only to `state_dir`
  (`/var/lib/meteocore`) and `/tmp`, both emptyDirs or volumes.
- **Paths:** `config.toml` at `/data`, `collections.d` and `colormaps.d`
  resolved against it.
- **ConfigMap volumes are symlinks:** kubelet mounts each key as a symlink
  into `..data/`. The `collections_dir` and `colormaps_dir` loaders take a
  file by `Path::is_file()`, which follows symlinks;
  `DirEntry::file_type().is_file()` does not, and would load nothing under
  the chart.
- **Required keys:** `[server] host` and `port`, and a collection's `title`
  and `description`. The chart's default config and sample collection
  carry them.
- **Health:** the startup probe reads `/health`, which answers from boot
  (#317): 200 while collections load, 503 only once loading settled and
  every collection failed, 200 with no collections. It passes within
  seconds of the bind, so a load longer than its 10 minutes never restarts
  the pod. The readiness probe reads `/health?loaded`: 503 while
  collections load, until `[server] startup_readiness_grace_secs` (300 s)
  after the load started with some collection served, so a rolling update
  keeps the old pod serving.
  Liveness is a TCP check.
- **Metrics:** `/metrics` on the main port, for the ServiceMonitor; with
  `opsPort`, on `--ops-listen 0.0.0.0:<opsPort>` behind a ClusterIP Service
  of its own, scraped under the same `job`. The probes stay on the main port.
- **Shutdown:** the SIGTERM flush of `state_dir` snapshots must finish
  within `terminationGracePeriodSeconds`, 60 s.
- **Open files:** engines keep local files open while they serve them,
  one descriptor per catalogued local GeoTIFF file (never mapped) and per
  catalogued local NetCDF file (`max_files`, 1024 by default). At boot,
  before any engine loads, `fd_limit::raise` lifts the soft
  `RLIMIT_NOFILE` to the hard limit (on macOS within
  `kern.maxfilesperproc`), logs `Open-file limit` at INFO, and WARNs when
  the result is below `fd_limit::MIN_OPEN_FILES` (8192). The chart sets
  no limit: the container runtime's hard limit (524288 or more under
  common containerd and Docker defaults) is what the server reaches; a
  runtime whose hard limit is 1024 needs `--ulimit nofile` or its
  equivalent. Past the limit the listener cannot accept connections.
- **Dashboard:** the chart ships `docker/grafana/dashboards/
  meteocore-overview.json` compacted in a ConfigMap, at most 1 MiB;
  `helm.yml` fails above 900 KB rendered.
