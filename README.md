# MeteoCore

A high-performance modular meteorological data server built in Rust. Implements [OGC API - EDR 1.2](https://ogcapi.ogc.org/edr/), [OGC API - Features 1.0](https://ogcapi.ogc.org/features/), [OGC API - Maps 1.0](https://ogcapi.ogc.org/maps/), [OGC API - Tiles 1.0](https://ogcapi.ogc.org/tiles/), [OGC WMS 1.3.0](https://www.ogc.org/standard/wms/), and [OGC 3D Tiles 1.1](https://www.ogc.org/standard/3dtiles/) over the same data sources. OGC API - Maps, Tiles and Features are composed as building blocks of one shared OGC API at the server root — one landing page, conformance declaration, OpenAPI document and collection catalog, each collection linking every access mechanism it offers ([#789](https://github.com/mrauhala/meteocore/issues/789)). Each standard is also served as its own per-API service (`/edr`, `/features`, `/maps`, `/tiles`, `/wms`, `/3dtiles`). A built-in `/preview` SPA renders every configured collection on a MapLibre canvas for quick visual smoke-testing; a bundled CesiumJS viewer serves volumetric 3D Tiles collections.

## Workspace Crates

### Foundation

| Crate | Description |
|-------|-------------|
| `ds-core` | Domain traits (`EdrEngine`, `FeatureEngine`, `MapEngine`, `VolumeEngine`), shared types (CRS, GeoTransform, PropertyValue), config parsing. No framework deps. |
| `api-common` | Shared Common collection validation, responses, navigation, metadata and OpenAPI for EDR/Maps/Tiles/Features; [supported discovery controls](crates/api-common/README.md). |
| `ds-storage` | Unified S3 / HTTP / local-filesystem object store, used by every engine that fetches remote data. |
| `ds-render` | Raster colorization (LUT + linear gradient), RGB composites and PNG encoding. No framework deps. |
| `ds-mvt` | Mapbox Vector Tile encoder + weighted LRU cache. Used by `api-tiles` to serve `?f=mvt` from `FeatureEngine` collections. |
| `ds-3dtiles` | Framework-free OGC 3D Tiles encoder — `.pnts` point clouds, glTF `.glb` isosurfaces (marching tetrahedra), echo-top column meshes, and cylindrical voxel grids. No framework deps. |

### Data Engines

Each engine implements one or more of the core traits.

| Crate | Traits | Source |
|-------|--------|--------|
| `engine-csv` | `EdrEngine` + `FeatureEngine` + `MapEngine` | CSV files with fixed `location, latitude, longitude, time, …` columns; map layers draw stations as markers coloured by value |
| `engine-bufr` | `EdrEngine` + `FeatureEngine` + `MapEngine` | WMO BUFR SYNOP/SHIP station reports from a polled directory or a WIS2 subscription, held in a time-windowed store; map layers draw stations as markers coloured by value |
| `engine-geojson` | `FeatureEngine` | GeoJSON FeatureCollection files (WGS84 only) |
| `engine-geotiff` | `EdrEngine` + `MapEngine` | Cloud-Optimized GeoTIFF (local dir, S3, or STAC catalog) |
| `engine-grib` | `EdrEngine` + `MapEngine` | GRIB2 NWP data via JSON/wgrib2 index sidecars (ECMWF IFS, NOAA GFS), or files found by name, one message each (MSC GDPS, DWD ICON and ICON-EU) |
| `engine-odim` | `EdrEngine` + `MapEngine` (composites); `EdrEngine` + `MapEngine` + `VolumeEngine` + `FeatureEngine` (polar volumes) | ODIM_H5 weather radar — 2-D composites (FMI / DMI / SMHI / OPERA) and native polar volumes (`odim-volume`, one collection per radar site); pure-Rust HDF5 |
| `engine-querydata` | `EdrEngine` + `MapEngine` | FMI QueryData (`.sqd`) binary files, memory-mapped |
| `engine-zarr` | `EdrEngine` + `MapEngine` | Zarr V2/V3 multidimensional arrays with CF metadata (local, S3, HTTP); optional Icechunk repositories |
| `engine-satellite` | `EdrEngine` + `MapEngine` | Geostationary satellite imagery: GOES-R ABI NetCDF-4 scans, Himawari-9 AHI ISatSS tiles and NOAA's hourly GMGSI global mosaic (NOAA open data on AWS, or a local mirror), one parameter per band/product, each with its own time axis |
| `engine-netcdf` | `MapEngine` + `EdrEngine` | CF-NetCDF gridded forecasts and analyses (MET Norway MEPS per-lead files first) from a local directory, or remote: read in place by HTTP range from a server that cannot be listed, or through OPeNDAP (thredds.met.no's MEPS): one layer per variable, pressure levels as the vertical axis, model runs from `forecast_reference_time` as EDR instances, EDR position/area/radius/trajectory/cube, wind speed derived from u/v |
| `engine-postgis` | `EdrEngine` + `FeatureEngine` + `MapEngine` | PostgreSQL/PostGIS observation tables (TimescaleDB compatible); map layers draw stations as markers coloured by value, and lightning events by age |
| `engine-station-grid` | `MapEngine` + `EdrEngine` + `FeatureEngine` | Derived: one time slice of a station collection (CSV, BUFR, PostGIS stations) interpolated on the fly (IDW, ADW, nearest) onto a CRS84 analysis grid, served as map layers and through EDR, with each station's leave-one-out residual as Features (see [Station grid](#station-grid)) |
| `engine-period` | `MapEngine` + `EdrEngine` | Derived: rolling-window statistics over a gridded observation collection's frames, radar rain accumulation first (Z–R rain rate × time, summed over the last hour, three hours, a day), served as map layers and through EDR with each window's coverage (see [Period products](#period-products)) |

### OGC API Plugins

The [OGC API Common Parts 1–4 matrix](docs/ogc-api-common-matrix.md) compares
EDR, Maps, Tiles and Features against approved standards and current draft
baselines, with implementation gaps and evidence for standards experimentation.

| Crate | Plugin | Conformance |
|-------|--------|-------------|
| `api-edr` | [OGC API - EDR 1.2](https://www.opengis.net/doc/IS/ogcapi-edr-1/1.2) | ogcapi-common-1: core, landing-page, oas30; ogcapi-common-2: collections, json, html; ogcapi-edr-1 1.2: core, collections, queries, instances, json, geojson, edr-geojson, covjson, html, oas30, each also as 1.1 except instances ([status](crates/api-edr/README.md)) |
| `api-features` | [OGC API - Features 1.0](https://docs.ogc.org/is/17-069r4/17-069r4.html) | core, oas30, geojson |
| `api-maps` | [OGC API - Maps 1.0](https://docs.ogc.org/is/20-058/20-058.html) | core, collection-map, styled-map, background, spatial-subsetting, scaling, datetime, crs, png, jpeg |
| `api-tiles` | [OGC API - Tiles 1.0](https://docs.ogc.org/is/20-057/20-057.html) | ogcapi-tiles-1: core, tileset, tilesets-list, geodata-tilesets, datetime, png, jpeg, mvt; tms 2.0: tilematrixset, json-tilematrixset; at the shared root also ogcapi-maps-1: tilesets |
| `api-wms` | [OGC WMS 1.3.0](https://portal.ogc.org/files/?artifact_id=14416) | GetCapabilities, GetMap, GetFeatureInfo, GetLegendGraphic |
| `api-3dtiles` | [OGC 3D Tiles 1.1](https://docs.ogc.org/cs/22-025r4/22-025r4.html) | point clouds (`.pnts`), glTF mesh content (`.glb` — isosurface + echo-top), cylindrical voxels (`.glb`, `EXT_primitive_voxels` draft); bundled CesiumJS viewer SPA |

### Binary

| Crate | Description |
|-------|-------------|
| `server` | The deployable binary. Composes the plugins above into a single axum router, wires CORS, admin bearer-token auth (`/admin/*` only), and metrics, embeds the `/preview` MapLibre SPA, and owns config + hot-reload. |

## Quick Start

```bash
cargo build                  # Build all crates
cargo test                   # Run all tests
cargo run -p server          # Start server (reads config.toml)
cargo check -p <crate>       # Type-check a single crate
```

### Production Build

```bash
cargo build --release -p server
./target/release/server
```

The release binary is self-contained — deploy it alongside `config.toml` and your data files.

Building needs Rust 1.91 or newer, or 1.95 or newer with `--features
icechunk`, which the Docker image and the release binaries are built with:
zarrs 0.23 and icechunk 2.3 set those minimums. GRIB's CCSDS decoder builds
the bundled libaec, which needs CMake, and libclang for its bindings.

### Release binaries

Each GitHub release carries the server, named `dataserver`, for:

| Platform | Archive |
|---|---|
| Linux x86_64, arm64 | `meteocore-<tag>-x86_64-unknown-linux-gnu.tar.gz`, `…-aarch64-unknown-linux-gnu.tar.gz` |
| macOS Apple Silicon, Intel (macOS 11 or later) | `…-aarch64-apple-darwin.tar.gz`, `…-x86_64-apple-darwin.tar.gz` |
| Windows x86_64 | `…-x86_64-pc-windows-msvc.zip` |

`SHA256SUMS` lists every archive's checksum. Each archive also holds
`README.md`, the licence files and `THIRD-PARTY-NOTICES.txt` (see
[License](#license)). The Docker image remains the production deployment.

- **macOS:** the binaries are not notarized. A copy downloaded with a browser
  is quarantined and Gatekeeper refuses to start it; clear that with
  `xattr -d com.apple.quarantine dataserver`. `curl` and `gh release download`
  downloads are not quarantined. macOS allows only 256 open files per shell
  by default; the server raises its own limit at boot, up to
  `kern.maxfilesperproc`, and logs the result as `Open-file limit`.
- **Windows:** needs the Microsoft Visual C++ 2015–2022 Redistributable (x64),
  which most machines already have. The release build checks that the exe
  imports no DLL but that runtime's, the Universal CRT's and Windows' own.
  The binary is not signed. A zip downloaded with a browser carries the Mark
  of the Web, which Explorer passes on to the files it extracts, and
  SmartScreen then warns before `dataserver.exe` starts: unblock the zip
  before extracting it, with `Unblock-File .\meteocore-<tag>-x86_64-pc-windows-msvc.zip`
  in PowerShell, or `Unblock-File .\dataserver.exe` after. `curl` and
  `gh release download` downloads carry no mark. Only Ctrl+C shuts the
  server down gracefully, flushing engine state; closing the console window
  stops it without the final `state_dir` save.
- **Files on Windows** behave differently in three ways:
  - A QueryData file stays memory-mapped while its run is loaded. On
    Windows Server 2025, as on Linux and macOS, renaming another file over
    it and deleting it both succeed, and the loaded run keeps its values
    until the poll drops it: the Windows CI job records this on every run.
    Older Windows versions, or other tools holding the file, may still
    answer "Access is denied"; have a cleanup job retry a refused delete.
  - Files have no inode number, so a local GeoTIFF or QueryData file
    replaced by another of the same size and modification time goes
    unnoticed, and the old file's data is served until its size or
    modification time changes. Linux and macOS see the replacement's new
    inode.
  - No directory sync follows the rename that saves a `state_dir`
    snapshot, so after a power cut or a crash of Windows itself the
    snapshot before the last one can come back.
- **Memory:** jemalloc, and with it the `jemalloc_*` metrics, is in every
  build but the Windows one. The server turns on jemalloc's background
  threads at startup, so freed pages go back to the OS over jemalloc's 10 s
  decay even in an arena that has gone quiet. On macOS jemalloc has no
  background threads; the server logs that at INFO and carries on. The
  `jemalloc options` startup log line shows the effective values. jemalloc's
  symbols are prefixed, so it reads its options from `_RJEM_MALLOC_CONF`,
  never `MALLOC_CONF`, and a `background_thread` set there wins over the
  server's.
  `MALLOC_ARENA_MAX` reaches only C libraries that use glibc `malloc`.
  `process_resident_memory_bytes` and `process_swap_memory_bytes` are read
  from `/proc` and stay 0 off Linux.

### Deploy on Kubernetes

The Helm chart in [`charts/meteocore`](charts/meteocore/README.md) runs the
container image. Each release publishes it, with the server's version, on two
channels:

```bash
# OCI, on ghcr.io beside the image
helm install meteocore oci://ghcr.io/mrauhala/charts/meteocore --version <version>

# The classic repository
helm repo add meteocore https://mrauhala.github.io/meteocore
helm install meteocore meteocore/meteocore --version <version>
```

With no values the chart serves a small sample collection, as uid 999 with a
read-only root filesystem, and passes the `restricted` Pod Security Standard.
`config.toml`, collections and palettes come from chart values or existing
ConfigMaps, and secrets such as `ADMIN_TOKEN` from existing Secrets. Keep one
replica unless request load needs more: every replica polls every source
itself. The [chart README](charts/meteocore/README.md) describes every value.

### Connections

The server speaks HTTP/1.1 and HTTP/2 without TLS (h2c, by prior
knowledge) on one port, and bounds how long a connection may stay open
without doing anything:

- A client has 130 s to send a request head, and an HTTP/1.1 keep-alive
  connection is closed after 130 s idle between requests. That is longer
  than common reverse proxies keep an idle upstream connection (60 s for
  nginx and cloud load balancers, 90 s for Traefik, 2 min for Caddy), so a
  proxy closes its own idle connections first.
- An HTTP/2 connection nothing has been read from for 30 s is pinged, and
  closed when the ping is not answered within 30 s.
- A connection is closed when the client takes no byte of a response for
  60 s while the server has more to send, as nginx's default `send_timeout`
  does. A client that keeps reading, however slowly, gets the whole
  response.
- A client has 60 s from a request's head to send its body. Only `/mcp`
  reads request bodies.
- An HTTP/2 connection may have 100 requests open at once, the least
  RFC 9113 recommends; a client or proxy that needs more opens another
  connection.
- The server keeps at most 4096 connections open. At that many it accepts
  no more until one closes, logging a warning at most once a minute; new
  connections wait in the kernel's accept queue meanwhile.

None limits how long a request takes, or how long a response that the
client keeps reading takes to download. They are fixed; a reverse proxy in
front keeps its own header, idle and response timeouts, which apply first
to its clients.

### Command-Line Options

```
Usage: server [OPTIONS]

Options:
  --collections <id1,id2,...>   Only load collections with these IDs (comma-separated).
                                All others are silently skipped. Useful for smoke-testing
                                a single collection without editing config.toml.
  --host <HOST>                 Bind host. Overrides [server].host (CLI wins over config).
  --port <PORT>                 Bind port. Overrides [server].port (CLI wins over config).
                                Must be 1..=65535.
  --ops-listen <IP:PORT>        Serve /metrics there, not on the public port.
                                Overrides [server].ops_listen.
  --config <PATH>               Config file path. Overrides the CONFIG_PATH env var and the
                                ./config.toml default. A path given here that does not exist
                                is a hard error.
  --auto-collections <DIR>      Auto-discover collections from a directory (repeatable).
                                Synthesizes collections from the data files found, with no
                                config.toml. zarr/grib/querydata/csv/geojson (see below).
  -h, --help                    Print this help and exit.
```

Each flag also accepts the `--flag=value` spelling (e.g. `--port=8011`). The
parser is hand-rolled (no `clap`); `BASE_URL` still wins over `--host`/`--port`
for generated links.

**No-config boot.** If the default config path (`./config.toml`) is absent **and**
no `--config` is given, the server starts from built-in defaults — host
`127.0.0.1`, **auto-selecting the first free port at or above 8000** (scanning up
to 100 ports). With no `--auto-collections` it comes up empty (it answers
`/health` and an empty `/collections`, and can be populated via
`POST /admin/collections/reload`). A port pinned by config or `--port` is **not**
auto-scanned: a bind conflict is fatal.

```bash
server                                 # no config.toml -> 127.0.0.1, first free port >= 8000
server --port 9000                     # explicit port; conflict is fatal (no scan)
server --config /etc/mc.toml           # explicit config; missing path is an error
server --auto-collections ./data       # serve a directory of data with no config.toml
```

#### Auto-collections (`--auto-collections <DIR>`)

Point the server at a directory and it **synthesizes collections from the data
files on disk** — no `config.toml` needed (combine with the no-config boot above
for a zero-config `server --auto-collections ./data`). The flag is repeatable to
scan several roots. Synthesized collections are merged with any config-file
collections and validated together (duplicate ids are rejected).

**Mapping:** each immediate **subdirectory** of a root becomes a collection (id =
slugified directory name); data files sitting **loose** in the root are grouped
the same way under the root's name. Detection per directory (first match wins):

| On disk | Becomes | APIs |
|---------|---------|------|
| `zarr.json` / `.zgroup` / `.zarray`, or a `*.zarr` dir name | one `zarr` collection | EDR, WMS, Maps, Tiles |
| `*.sqd` | one `querydata` collection | EDR, WMS, Maps, Tiles; model runs from the files |
| `*.grib2`/`*.grb2` **with** `*.index`/`*.idx` sidecars | one `grib` collection | EDR, WMS, Maps, Tiles; `index_format` inferred (`.idx`→wgrib2, `.index`→ecmwf-json) |
| `*.grib2` **without** index sidecars | _(skipped)_ | the GRIB engine needs prebuilt indexes |
| `*.tif`/`*.tiff` (GeoTIFF), `*.h5`/`*.hdf5` (ODIM) | _(skipped)_ | **phase 2** — needs filename-template inference (#411) |
| `*.geojson` | one `geojson` collection **per file** | Features, Tiles (MVT) |
| `*.csv` | one `csv` collection **per file** | EDR, Features; columns are positional: `location,latitude,longitude,time,<params…>` |

Each collection enables **all APIs relevant to its type** so the data is
browsable in `/preview` (with a parameter selector) out of the box. Raster/grid
collections (zarr/grib/querydata) render via a **default colormap** when no
`[wms]` block is configured — the colormap *range* is generic (viridis `0..1`),
so weather data in physical units renders but with poor colour contrast until you
add a per-collection `[wms]` colormap with `min`/`max` (or auto-scaling lands,
[#320](https://github.com/mrauhala/meteocore/issues/320)).

Pointing `--auto-collections` directly at a single Zarr store (rather than its
parent) also works. Hidden folders, such as rsync's `.~tmp~` staging folder,
and files still being written (a hidden `.name`, `*.tmp`, `*.part`) are
skipped. **Symlinks are followed** — a symlinked subdirectory or data file is
scanned like a real one (operators commonly symlink data into a serving
directory). This is the same trust model as `collections_dir`: whoever can write
the scan root controls what is served, so keep it writable only by trusted
principals.

**Phase 1 limitations:** GeoTIFF and ODIM (the filename-timestamped formats) are
deferred to phase 2. Auto-collections are resolved once at startup;
`POST /admin/collections/reload` re-reads `config.toml`/`collections_dir` but does
not re-scan the auto roots.

### Environment Variables

| Variable | Default | Description |
|----------|---------|-------------|
| `CONFIG_PATH` | `./config.toml` | Path to the server configuration file (the `--config` flag takes priority) |
| `LOG_FORMAT` | human-readable | Set to `json` for newline-delimited JSON logs (production / Loki ingestion) |
| `RUST_LOG` | `info` | Log level filter, e.g. `server=debug,engine_geotiff=warn` |
| `ADMIN_TOKEN` | _(none — admin endpoints off)_ | Bearer token required for the admin endpoints, `POST /admin/collections/reload` and `GET /admin/cache-plan`. When unset, they answer 403. Surrounding whitespace is trimmed; an empty or whitespace-only value, here or in `[server] admin_token`, counts as unset and logs a WARN naming it. Set it here rather than in the config file: `[server] admin_token` works but logs a WARN. After 60 requests with a missing or wrong token in a minute, further ones answer 429 with `Retry-After`; the right token is still accepted. |
| `MC_RENDER_TIMEOUT_MS` | `3000` | Absolute queue + raster render deadline for WMS/Maps/Tiles (and MVT encoding), in milliseconds; 0 rejects uncached work, maximum one day. Timeout returns 503 + Retry-After. In-flight CPU work keeps its permits until completion; remote GeoTIFF reads stop at the same deadline. Restart to change. |
| `MC_FEATURE_INFO_TIMEOUT_MS` | `10000` | Absolute deadline of a WMS GetFeatureInfo, in milliseconds, counted from admission: it covers the wait for a slot in the shared render queue and the engine's reads (a position query, or a pick of the features a layer draws), which run on the query runtime EDR queries also use. Its own, apart from `MC_RENDER_TIMEOUT_MS`, because a cold position query can take longer than a render, and apart from EDR's fixed 30 s query deadline. 0 turns every GetFeatureInfo that reads a value into a 503, maximum one day. Timeout returns 503 + Retry-After. Restart to change. |
| `MC_RENDER_QUEUE_CAPACITY` | `3 × render slots` | Process-wide cap on requests waiting for raster memory or a shared render slot; legend images count, 3D Tiles contents wait in a queue of their own. A full queue returns immediate 503 + Retry-After; 0 allows only immediately available slots. Cached responses bypass admission. Restart to change. |
| `MC_…_CACHE_MB`, `MC_…_MEMORY_MB` | — | **Deprecated:** the cache and budget sizes are [`[memory.caches]`](#cache-and-budget-sizes-memorycaches) keys, whose table lists each variable beside its key. Deprecated since 0.16.0: until 0.18.0 a variable set still sizes its cache or budget, as before, and logs one WARN naming its key; from 0.18.0 it is ignored, with a WARN still. A key set wins over its variable, with one WARN. `MC_EDR_LOCATIONS_MEMORY_MB` is ignored already. |
| `MC_NETCDF_EDR_QUERY_MB` | `544` | Most decoded bytes one NetCDF EDR query may read, in MiB, counted from the files' metadata before any read: each read at what it decodes, a whole field its size (4.06 MB for MEPS), a window read through OPeNDAP its cells × the levels of its hyperslab × 4 bytes (208 bytes for a point's 2 × 2 cells at 13 levels); a trajectory counts the (step, level) fields its path reads, a cube the levels its `z` positions take. Read whole, the default admits one parameter over a whole MEPS run (67 leads) as the client sees it, including a derived wind speed, which reads both of its components (134 fields, 519 MiB); three variables over a run do not fit, nor one over a run at all 13 MEPS pressure levels (871 fields). Through OPeNDAP windows hardly count, and `MC_NETCDF_EDR_QUERY_READS` binds first. Over it the query is a 400 naming the fields and the limit. |
| `MC_NETCDF_EDR_QUERY_READS` | `200` | Most field reads one NetCDF EDR query may make, counted from the same plan before any read, whatever the access: a field of one level is one read, and through OPeNDAP one request is one, holding the window of every level a query asks of one variable at one step, and the windows of a step's variables up to 16 planes (variables × levels). Through OPeNDAP a six-variable surface meteogram over a 67-lead MEPS run is 67 reads, one variable at every pressure level over the run 67, a derived wind speed 134; at up to 0.55 s per request, four at a time, 200 reads take about 27 s, inside the 30 s EDR deadline. Three variables at every level over a whole run (201 reads, a 13-level variable filling a request alone) are just over it. Read whole (a local file, by range), `MC_NETCDF_EDR_QUERY_MB` binds first, at 140 MEPS fields. Over it the query is a 400 naming the reads and the limit. |
| `MC_STATION_GRID_WORKERS` | half the CPUs, 1–4 | Station-grid analyses computed at once, on their own pool, never on the request runtime. Restart to change. |
| `MC_COG_TILE_CONCURRENCY` | `16` | Max concurrent remote-COG tile (byte-range) fetches in the shared fetch pool, across all renders. A projected WMS view (EPSG:3857/3067/3035) renders one meta-tile at a time with only a few fetches in flight, so raising this does not shorten its first view; a whole-viewport render (WMS EPSG:4326, a Maps image) fetches all its missing tiles at once and does wait on the pool. Raise it (e.g. 32–64) when cold renders queue on a high-latency object store. Value must be ≥ 1. |
| `MC_COG_PREWARM_MB` | `32` | Per-frame cap, in MiB of encoded tiles, on the poll-time pre-warm of newly discovered remote COG frames, which reads them into the collection's tile cache so their first view needs no storage round trips. Also at most 1/8 of the collection's tile cache, raised to its keep floor up to 1/4 of the cache, so a cache elastic memory has shrunk still warms the newest frame whole, and a cache shrunk under pressure does not give one frame half of what it holds. Levels are taken coarsest first while they fit, so a larger file still gets its overviews. A collection no request has read for two poll intervals, and at least 30 minutes, warms only its newest frame and keeps only that frame in its tile cache; the poll after a read warms every new frame again. Start-up counts as a read, so the polls after a restart warm every new frame. `0` turns the pre-warm off. Restart to change. |
| `MC_ALLOW_INLINE_DB_URL` | _(unset)_ | Set to `1` to allow a literal `postgres://` URL in TOML instead of `dsn_env` (development only). |
| `_RJEM_MALLOC_CONF` | _(unset)_ | jemalloc options, e.g. `background_thread:false` to turn off the background purging the server enables at startup. Plain `MALLOC_CONF` is not read: jemalloc's symbols are prefixed. Not on Windows. |

### Sizing render memory on larger hosts

`[memory.caches] render_budget` bounds transient output buffers, not total process RAM.
Size it from the largest common viewport and intended concurrent renders:
`width × height × 32 × concurrent renders / 1048576` MiB. For 2702×1925
frames this is 159 MiB per render: the conservative 1024 MiB default fits six,
whereas `render_budget = 4096` fits all 24 render slots on a 12-core host.
On a shared 64 GiB server with roughly 30 GiB available at normal load, 4096 MiB
is a reasonable starting point; leave headroom for source decoding, caches,
nowcasting, the database and other services. Set it in `config.toml`; a
reload resizes the budget in place. (The deprecated `MC_RENDER_MEMORY_MB`
still works until 0.18.0, and needs a restart.)

An RGB composite render holds one value plane per band, so it charges
`32 + 16 × (bands − 1)` bytes per output pixel: a four-band Airmass frame
costs 2.5 times a single-parameter one, and a three-band Night Microphysics
frame twice.

Short timeline bursts wait for memory without occupying CPU slots. Sustained
load still has finite capacity: watch `render_queue_depth`,
`render_queue_rejected_total`, `tiles3d_queue_rejected_total`, `render_deadline_exceeded_total`, and host
available memory during busy weather. `render_phase_seconds` shows whether
served renders wait in the queue or in the engine read, or spend their time
on pixels, which `render_image_seconds` splits by output size and format. More RAM cannot remove CPU or upstream
I/O bottlenecks. Clients should retry 503 responses according to `Retry-After`
with bounded backoff, and cap concurrent full-resolution frame prefetches.
Keep the three-second interactive deadline unless measurements justify a
change; raising it alone increases latency and queued work.

### Fuzz Testing

Fuzz targets live in `fuzz/` (separate from workspace, uses `cargo-fuzz` + `libfuzzer`). Requires nightly.

```bash
cargo install cargo-fuzz                                          # One-time setup
cargo +nightly fuzz run fuzz_tiff_metadata -- -max_total_time=60  # Fuzz TIFF parser
cargo +nightly fuzz run fuzz_geo_transform -- -max_total_time=60  # Fuzz CRS transforms
```

Seed corpus in `fuzz/corpus/fuzz_tiff_metadata/` — add real GeoTIFF files for better coverage.

## Architecture

### Core Traits

Four core traits, each corresponding to one or more APIs:

| Trait | APIs | Description |
|-------|------|-------------|
| `EdrEngine` | OGC API - EDR 1.2 | Time-series queries (position, area, locations) returning CoverageJSON |
| `FeatureEngine` | OGC API - Features 1.0, OGC API - Tiles 1.0 (MVT) | Paginated spatial feature queries returning GeoJSON; vector tiles are encoded from the same query via `ds-mvt` |
| `MapEngine` | OGC API - Maps 1.0, OGC WMS 1.3.0, OGC API - Tiles 1.0 (raster) | Raster tile rendering returning PNG/JPEG/WebP |
| `VolumeEngine` | OGC 3D Tiles 1.1 | Volumetric point clouds and voxel grids — radar polar volumes rendered as `.pnts`, glTF isosurfaces, echo-top meshes, and cylindrical voxels |

Traits are separate — not all engines need to support all APIs. Engines return domain types, never JSON/XML. Serialization belongs in the API crates.

### Dependency Rules

- **ds-core** has no framework dependencies. Only chrono, serde, thiserror, toml.
- **ds-render** has no framework dependencies. Only ds-core and `png`.
- **API crates** depend only on ds-core (and ds-render for api-wms/api-maps), not on any engine crate.
- **CORS** is applied at the server level (`server/src/main.rs`), not in individual API crates.
- **CRS and GeoTransform** live in ds-core (`ds_core::geo`), shared by all engines.

### Collection Routing

Each API has its own state struct — a registry of engines keyed by collection ID:

| State type | Engine map key type | Used by |
|------------|---------------------|---------|
| `EdrState` | `Arc<dyn EdrEngine>` | `api-edr` |
| `FeaturesState` | `Arc<dyn FeatureEngine>` | `api-features` |
| `MapsState` | `Arc<dyn MapEngine>` | `api-maps` |
| `TilesState` | `Arc<dyn MapEngine>` (raster) + `Arc<dyn FeatureEngine>` (vector/MVT) | `api-tiles` |
| `WmsState` | `Arc<dyn MapEngine>` | `api-wms` |
| `TilesState3d` | `Arc<dyn VolumeEngine>` | `api-3dtiles` |

Handlers look up the engine for a request's `{id}` path segment from the appropriate `HashMap<String, Arc<dyn …>>`. The `apis` config field is enforced at load time — only collections listing a given API in their `apis` array are wired into that API's state. Tiles keeps two independent maps (`map_engines` for raster, `feature_engines` for MVT) because a collection may serve one or both.

Tiles (raster) reuses `MapEngine` — z/x/y coordinates are converted to a bbox via TileMatrixSet math and passed to `MapEngine::get_raster_tile()`.

### State Architecture

Each state struct is wrapped in `Arc<ArcSwap<…>>` for lock-free reads and atomic swaps on reload. `ServerState` (in `server/src/admin.rs`) owns all six `ArcSwap` pointers plus the health registry and GeoTIFF engine list (kept separately for the poll runtime). Engine loading lives in `admin::load_collections()`, called by `POST /admin/collections/reload` for the whole config and by startup for each collection on its own: the server serves from boot and publishes each collection to the registries once it is built (#317).

The render semaphore (`[server] render_concurrency`, default 2× CPU cores, minimum 8) and rendered-image cache are shared across `MapsState`, `TilesState`, and `WmsState`. `TilesState3d` instead holds its own 3D Tiles content pool (`api_3dtiles::CONTENT_SLOTS`, ¼ CPU cores, minimum 2), shared by `.pnts`, the `.glb` isosurface/echo-top meshes and voxels, so slow cold 3D computes serialize among themselves and never occupy raster render slots; it also has its own content cache (`api-3dtiles/src/cache.rs`). The semaphore uses `acquire().await` so excess requests queue rather than fail. The 2× factor reflects loose CPU ownership — libpng decode bursts and bilinear-sample passes interleave, leaving the slot idle a non-trivial fraction of its wall time.

## Route Structure

The shared OGC API root (Maps + Tiles + Features building blocks; Tiles Table 8 layout):

```
/                                              OGC API landing page (also links EDR, 3D Tiles, WMS)
/api                                           OpenAPI definition of the shared API (JSON)
/api/docs                                      Swagger UI
/conformance                                   Common + Maps + Tiles + Features conformance classes
/collections                                   Collection catalog (search/paging as per-API)
/collections/{id}                              Collection: map, styles, map/vector tileset and items links
/collections/{id}/items                        Features (GeoJSON or HTML; bbox, datetime, sortby, property filters)
/collections/{id}/items/{featureId}            Feature
/collections/{id}/map                          Map (default style)
/collections/{id}/styles                       Styles
/collections/{id}/styles/{styleId}/map         Styled map
/collections/{id}/styles/{styleId}/legend      Style legend (JSON or PNG), Tiles-only collections too
/collections/{id}/map/tiles                    Map tilesets
/collections/{id}/map/tiles/{tms}              Map tileset metadata
/collections/{id}/map/tiles/{tms}/{z}/{row}/{col}                  Map tile (PNG/JPEG/WebP)
/collections/{id}/styles/{styleId}/map/tiles[/{tms}[/{z}/{row}/{col}]]  Styled map tilesets / tileset / tile
/collections/{id}/tiles                        Vector tilesets
/collections/{id}/tiles/{tms}                  Vector tileset metadata
/collections/{id}/tiles/{tms}/{z}/{row}/{col}  Vector tile (MVT)
/tileMatrixSets[/{tileMatrixSetId}]            Tiling schemes
```

Per-API services (the `/features`, `/maps` and `/tiles` services stay routed but
are no longer advertised from the landing page or the HTML workspace switcher —
the shared root serves all three):

```
/edr/                                          EDR landing page
/edr/api                                       EDR OpenAPI definition (JSON)
/edr/api/docs                                  EDR Swagger UI
/edr/conformance                               EDR conformance classes
/edr/collections                               EDR collection listing
/edr/collections/{id}                          EDR collection detail
/edr/collections/{id}/locations                EDR locations query
/edr/collections/{id}/locations/{loc_id}       EDR location data query (CoverageJSON)
/edr/collections/{id}/position                 EDR position query (CoverageJSON)
/edr/collections/{id}/area                     EDR area query (CoverageJSON)

/features/                                     Features landing page
/features/api                                  Features OpenAPI definition (JSON)
/features/api/docs                             Features Swagger UI
/features/conformance                          Features conformance classes
/features/collections                          Features collection listing
/features/collections/{id}                     Features collection detail
/features/collections/{id}/items               Feature items (paginated GeoJSON)
/features/collections/{id}/items/{feature_id}  Single feature (GeoJSON)

/maps/                                         Maps landing page
/maps/api                                      Maps OpenAPI definition (JSON)
/maps/api/docs                                 Maps Swagger UI
/maps/conformance                              Maps conformance classes
/maps/collections                              Maps collection listing
/maps/collections/{id}                         Maps collection detail
/maps/collections/{id}/map                     Get map (default style, PNG/JPEG/WebP)
/maps/collections/{id}/styles                  List available styles
/maps/collections/{id}/styles/{styleId}/map    Get styled map (PNG/JPEG/WebP)

/tiles/                                        Tiles landing page
/tiles/api                                     Tiles OpenAPI definition (JSON)
/tiles/api/docs                                Tiles Swagger UI
/tiles/conformance                             Tiles conformance classes
/tiles/tileMatrixSets                          List supported tiling schemes
/tiles/tileMatrixSets/{tileMatrixSetId}        Get tiling scheme definition
/tiles/collections                             Tiles collection listing
/tiles/collections/{id}                        Tiles collection detail
/tiles/collections/{id}/tiles                  List tilesets for collection
/tiles/collections/{id}/tiles/{tms}            Tileset metadata for one tiling scheme
/tiles/collections/{id}/tiles/{tms}/{z}/{row}/{col}              Get tile (PNG/JPEG/WebP, or MVT via ?f=mvt)
/tiles/collections/{id}/styles/{styleId}/tiles/{tms}/{z}/{row}/{col}  Get styled tile

/wms/?SERVICE=WMS&REQUEST=GetCapabilities      WMS 1.3.0 GetCapabilities (XML)
/wms/?SERVICE=WMS&REQUEST=GetMap&...           WMS 1.3.0 GetMap (PNG/JPEG/WebP)
/wms/?SERVICE=WMS&REQUEST=GetFeatureInfo&...   WMS 1.3.0 GetFeatureInfo (text, GeoJSON, HTML)
/wms/?SERVICE=WMS&REQUEST=GetLegendGraphic&... WMS 1.3.0 GetLegendGraphic (PNG/JPEG/WebP)

/3dtiles/                                      3D Tiles landing page
/3dtiles/collections                           3D Tiles collection listing
/3dtiles/collections/{id}                      3D Tiles collection detail (times, representations)
/3dtiles/collections/{id}/tileset.json         Root tileset (?representation=points|isosurface|echotop, ?quantity=, ?datetime=, ?threshold=, ?resolution=, ?min_value=)
/3dtiles/collections/{id}/content.pnts         Point cloud content (?quantity=, ?datetime=, ?min_value=)
/3dtiles/collections/{id}/content.glb          Mesh content — isosurface or echo-top (?representation=, ?quantity=, ?datetime=, ?threshold=, ?resolution=)
/3dtiles/collections/{id}/voxel/tileset.json   Cylindrical voxel tileset (?quantity=, ?datetime=, ?resolution=)
/3dtiles/collections/{id}/voxel/subtrees/*     Implicit tiling subtree files
/3dtiles/collections/{id}/voxel/content/*      Voxel glTF content chunks
/3dtiles/viewer                                Bundled CesiumJS SPA with collection/quantity/representation/resolution pickers and time scrubber

/preview                                       Built-in MapLibre SPA (cards + map for every collection; one without map tiles reads its EDR values at a map click)
/preview/manifest.json                         Aggregated discovery JSON consumed by the SPA
/preview/{*path}                               Embedded SPA assets (HTML, JS, CSS, vendored MapLibre)
/workbench/{hash}/{file}                       The HTML pages' stylesheets and scripts, at immutable content-hashed URLs

/admin/collections/reload                      POST: reload config and swap engines
/admin/cache-plan                              GET: every cache and admission budget, its size and where the size came from
/health                                        Per-collection health status
/metrics                                       Prometheus metrics (text format); on `[server] ops_listen` only, when set
/robots.txt                                    Crawler rules: landing pages, API, conformance, collection lists and collection pages only, plus the pages' styles and scripts
```

### Map requests (OGC API - Maps)

`/collections/{id}/map` and `/collections/{id}/styles/{styleId}/map` take the
Maps Part 1 core, background, spatial subsetting, scaling, date-time and CRS
parameters (#945, #894):

- **Area**: at most one of `bbox` (with `bbox-crs`), a spatial `subset` such as
  `subset=Lon(19:32),Lat(59:70)` (with `subset-crs`; `E`/`N` in a projected
  CRS; an axis left out or `*` keeps the extent) and `center` (with
  `center-crs`). Without any, the map is the collection's whole spatial extent.
- **Size**: `width` and `height` resample a map over an area; an omitted one
  keeps square pixels, and with both omitted the longer side is 1024 pixels.
  With `center`, or `scale-denominator` and no area, they set the extent
  around the point (default: the extent's centre) at the collection's native
  resolution or the requested scale; omitted, each is the other's value, else
  1024. `scale-denominator` over an area derives the size: one pixel spans
  scale × 0.28 mm on the ground at the map centre. Every size is capped at
  8000 pixels a side and 64 000 000 in all.
- **CRS**: `crs` takes a URI, safe CURIE or code (`EPSG:3857`); the default is
  the collection's `storageCrs` when it is one of the five output CRSs, else
  CRS84. Coordinates follow each CRS's axis order (EPSG:4326 latitude first,
  EPSG:3035 northing first).
- **Time**: `datetime` (an instant or an interval) or `subset=time(…)`. An
  instant snaps to an available time step; an interval renders the latest one
  inside it, and is a 404 when it holds none.
- **Background**: a map is transparent where it has no data unless
  `transparent=false` or a `bgcolor` (`0xRRGGBB`, `#RRGGBB` or a W3C colour
  name, default white) makes it opaque on that colour; `transparent=true`
  with a `bgcolor` gives those areas its colour at opacity 0. JPEG is always
  opaque. `void-color` and `void-transparent` paint the parts of the map
  outside its CRS (past a pole in CRS84, past the projection's area in
  EPSG:3067 and EPSG:3035) and default to `bgcolor` and `transparent`.
- **Headers**: every map carries `Content-Crs`, `Content-Bbox` (the rendered
  corners, in the CRS's axis order) and, on a collection with a temporal
  extent, `Content-Datetime` (the instant rendered).
- **Anything else** is a 400 naming the accepted parameters: `bbox`,
  `bbox-crs`, `subset`, `subset-crs`, `center`, `center-crs`, `width`,
  `height`, `scale-denominator`, `crs`, `datetime`, `bgcolor`, `transparent`,
  `void-color`, `void-transparent`, `f`, `quality`, `elevation`,
  `parameter-name` (#954). Names are case-sensitive, and a cache-buster such
  as `_` is rejected too.

### Map tile requests (OGC API - Tiles, Maps Map Tilesets)

Map tiles, `/collections/{id}/map/tiles/{tms}/{z}/{row}/{col}` and the styled
form at the shared root, and `/tiles/collections/{id}/tiles/…` on the per-API
service, take (#946):

- **Time** (Tiles DateTime): `datetime` (an instant or an interval, `a/b`,
  `../b`, `a/..`) or `subset=datetime(…)` (double-quoted RFC 3339 values,
  partial dates, `*`). An instant snaps to an available time step as before;
  an interval renders the latest one inside it. A selection with no time step,
  or a subset entirely outside the time axis, is an empty tile: `204 No
  Content`. `datetime` with a time subset, or any other subset axis, is a 400.
  `OGCAPI-datetime` names the instant rendered. Only an instant the engine
  draws exactly marks a tile `immutable`; a snapped one revalidates, and so
  does every instant of an engine with model runs, since Tiles names no run.
- **Size** (Maps Scaling, which Map Tilesets requires on map tiles):
  `width` and `height` override the tile matrix's 256 × 256 over the same tile
  area (one alone keeps square pixels); `scale-denominator` derives the size
  from the scale at the tile's centre, and is a 400 with `width` or `height`.
  Sizes are capped as for maps: 8000 a side, 64 000 000 in all.
- **Background** (Maps Background, which Map Tilesets requires on map
  tiles too): `bgcolor`, `transparent`, `void-color` and `void-transparent`,
  as on a map (#894). No tile reaches outside its CRS.
- **Anything else** is a 400 naming the accepted parameters: `f`, `datetime`,
  `subset`, `width`, `height`, `scale-denominator`, `parameter-name`,
  `elevation`, `quality`, `bgcolor`, `transparent`, `void-color`,
  `void-transparent`.

Vector tiles, `/collections/{id}/tiles/{tms}/{z}/{row}/{col}` at the shared
root and `?f=mvt` on the per-API service, take the same `datetime` and
`subset=datetime(…)` (#794): only features whose temporal geometry intersects
the instant or interval are encoded, as Features' `datetime` selects them, and
features without one always are. A time subset entirely outside the
collection's temporal extent is `204`; a collection without a time dimension
matches every time. Without a time, a tile holds the collection's default
features. The map tile parameters and unknown ones are 400s.

## Configuration

Edit `config.toml` to configure the server and data collections:

```toml
[server]
host = "0.0.0.0"
port = 8000
# base_url = "https://api.example.com"  # optional, for absolute links behind a proxy
# trust_proxy_headers = "x-forwarded"   # optional, per-request link base from the headers the proxy sets
# log_client_network = true             # optional, log each client's /24 (IPv4) or /48 (IPv6), never its address
# collections_dir = "collections.d"     # optional, load per-collection .toml files from directory
# metatile_cache_mb = 1024              # optional, global WMS meta-tile cache (MB); 0 disables meta-tiling
# rendered_cache_mb = 256               # optional, global rendered-image cache (MB) shared by WMS/Maps/Tiles; 0 disables it
# render_concurrency = 24              # optional, render CPU slots (default 2× CPUs, min 8); restart to change
# startup_concurrency = 4              # optional, collections the startup load builds at once (1–64)
# startup_readiness_grace_secs = 300   # optional, how long /health?loaded waits for the startup load (0: for every collection)
# ops_listen = "127.0.0.1:9000"         # optional, serve /metrics there and not on the public port; restart to change
# state_dir = "/var/lib/meteocore"      # optional, writable dir for engine state snapshots (WIS2 CAP alert sets, WIS2 BUFR report stores, GRIB catalogs, remote NetCDF file lists)

# [discovery]                                   # optional, top-level config.toml only
# catalogue = "https://wis2-gdc.weather.gc.ca"  # WIS2 Global Discovery Catalogue of WCMP2 records (default)

# [memory]                                      # optional, top-level config.toml only
# total_mb = 28672                              # the memory this server may use (MiB); detected when unset
# mode = "report"                               # "report" (default) shows the plan; "auto" applies it
# elastic = "report"                           # with mode = "auto": "off", "report" (default) proposes moves of
                                                # memory between caches, "apply" makes them (#1314)
# [memory.caches]                               # optional, top-level only: one key per process-wide cache/budget
# metatile = 8192                               # MiB, pinned (wins over [server] metatile_cache_mb)
# pvol_pixel = { min = 2048, max = 8192 }       # left to the plan within a floor and a ceiling

[[collections]]
id = "weather"
title = "Finnish Weather Observations"
description = "Hourly weather observations from Finnish weather stations"
data_path = "testdata/weather.csv"
apis = ["edr", "features"]     # optional, defaults to ["edr"]
engine_type = "csv"             # optional, defaults to "csv"

[[collections]]
id = "municipalities"
title = "Finnish Municipalities"
description = "Municipality boundaries from Statistics Finland"
data_path = "testdata/municipalities.geojson"
engine_type = "geojson"
apis = ["features"]

[[collections]]
id = "radar"
title = "FMI Radar Composite"
description = "Finnish Meteorological Institute radar reflectivity"
engine_type = "geotiff"
apis = ["edr", "wms", "maps", "tiles"]

[collections.geotiff]
filename_template = "radar_%Y%m%dT%H%MZ.tif"
parameter = "reflectivity"
unit = "dBZ"
nodata = 255                    # override if file lacks GDAL_NODATA
# undetect = 0                  # raw "no echo" value: null in EDR, as from ODIM files; maps unchanged
# Local directory:
# data_path = "testdata/radar"
# S3 with dynamic prefix:
endpoint = "https://s3.example.com"
bucket = "radar-data"
prefix_pattern = "%Y/%m/%d/"
time_window = "-PT2H"           # keep last 2 hours
max_files = 24

[collections.wms]
colormap = "radar_dbz"          # built-in colormap (or use color_stops for custom)
# webp_quality = 80             # optional, default WebP quality 1-100 (100 = lossless,
                                # the default); lossy suits continuous-tone layers

[collections.discovery]         # optional, see Discovery below
wis2_topic = "weather/surface-based-observations/weather-radar"
# wcmp2_record = "urn:wmo:md:<centre-id>:<local-id>"
```

### Server Config Fields

| Field | Required | Default | Description |
|-------|----------|---------|-------------|
| `host` | yes | — | Bind address |
| `port` | yes | — | Bind port |
| `base_url` | no | `http://{host}:{port}` | External base URL for absolute links (set when behind a reverse proxy) |
| `trust_proxy_headers` | no | `false` | Build each request's absolute links from the reverse proxy's forwarding headers instead of `base_url`. Name the header family your proxy sets; the other is ignored. `"x-forwarded"`: `X-Forwarded-Proto` + `X-Forwarded-Host` (+ `X-Forwarded-Port`; the first value, as the proxy is trusted to overwrite them) and `X-Forwarded-Prefix`. `"forwarded"`: RFC 7239 `Forwarded` alone (the last element across all its lines), which cannot carry a prefix. Without a usable header, `base_url`. `true` is deprecated and logs a WARN: it honours both families, `Forwarded` first. `X-Forwarded-Prefix` adds the path prefix a gateway stripped before proxying: with `X-Forwarded-Prefix: /open`, `/open/edr/collections` at the gateway links back under `https://<host>/open/`. The prefix replaces `base_url`'s own path rather than nesting below it. It is used only when the request has exactly one such header line with one value (a list or a second line, which a proxy that adds rather than overwrites leaves behind a client's, is ignored), at most 128 bytes, starting with `/`, each segment unreserved characters (`A-Z a-z 0-9 - . _ ~`) and none empty, `.` or `..`; a trailing `/` is dropped, and anything else is ignored. When the base has a path, the OpenAPI documents name it as their `servers`. Enable only behind a proxy that sets these headers, or removes a client's own, on every route, and that clients cannot bypass: otherwise a client chooses the links in its response, and a shared cache in front of the server could pass them on. Many proxies, Traefik and ingress-nginx among them, overwrite `X-Forwarded-*` but pass a client's `Forwarded` through: behind them use `"x-forwarded"`; with `true` that client would choose the links. **Upgrading with `true` already set:** the server also honours `X-Forwarded-Prefix`, which many proxies pass through from clients by default (nginx `proxy_pass`, ingress-nginx, Caddy, Traefik before 2.11.14 / 3.2.1); have the proxy set or remove it. |
| `log_client_network` | no | `false` | Add `client_network` to each line of the [request log](#structured-logging): the client's address cut to its /24 (IPv4) or /48 (IPv6). It is the connection's peer, unless `trust_proxy_headers` names a header family and the request carries it: then the **last** address in `X-Forwarded-For`, or `for=` of the last `Forwarded` element, which the closest proxy wrote. Earlier entries can be the client's own and are not used, so behind a chain of proxies this is what the last one saw. A last entry that is no IP address logs an empty string. A reload applies a change. |
| `collections_dir` | no | — | Directory of per-collection `.toml` config files (see [Per-File Collection Configs](#per-file-collection-configs)) |
| `colormaps_dir` | no | — | Directory of palette files loaded as named colormaps (one per file, name = file stem). Formats: `.toml` (colormap fields), GMT `.cpt`, GRLevelX/RadarScope `.pal` (Color/Color4/SolidColor[4] with per-bin gradients, values below the lowest entry render transparent per the GR display-threshold behavior, `Scale:`/`Offset:` inverted to data units, RadarScope mask tokens collapsed to one ramp, `ND:` → nodata color, `RF:` ignored), GDAL color-relief `.txt`/`.clr`, SLD `.sld` (ColorMap). Resolved relative to the config file's directory; re-read on reload. Missing directory is a hard error; other extensions are skipped (`.disabled` works). |
| `watch_collections_dir` | no | `false` | Auto-reload when files in `collections_dir` are added, changed, or removed. Debounced; runs on the background runtime. See trust-model note in [Per-File Collection Configs](#per-file-collection-configs). |
| `watch_debounce_ms` | no | `500` | Coalesce-window in milliseconds for the filesystem watcher (only used when `watch_collections_dir = true`). |
| `metatile_cache_mb` | no | `1024` | Alias of [`[memory.caches] metatile`](#cache-and-budget-sizes-memorycaches), which wins when both are set (with a warning). Size (MB) of the global EPSG:3857/3067/3035 meta-tile cache. Server-wide, not per-collection. `0` disables meta-tiling (projected GetMap reverts to a direct render; reload-reversible). A reload resizes the warm cache in place, keeping the tiles that fit; a size at which a new cache would have fewer shards, or over four times as many, starts an empty one. Consumed by WMS today; Maps/Tiles will share it when meta-tiling extends to them. |
| `rendered_cache_mb` | no | `256` | Alias of [`[memory.caches] rendered`](#cache-and-budget-sizes-memorycaches), which wins over it and the `[wms]` keys when set (with a warning). Size (MB) of the rendered-image cache: encoded images WMS, Maps and Tiles serve again on a repeated request. Server-wide, not per-collection. `0` disables it. Unset, the deprecated per-collection `[wms] rendered_cache_mb` still sizes it: the largest value among the WMS, Maps and Tiles collections, with a warning. When both are set, this key wins and the collection keys are ignored with a warning. A reload re-reads it and resizes the warm cache in place, keeping the images that fit; a size at which a new cache would have fewer shards, or over four times as many, starts an empty one. |
| `state_dir` | no | — | Writable directory for engine state snapshots. A WIS2-fed CAP collection keeps its alert set (alerts, zone polygons, withdrawals) in `<state_dir>/<collection id>.cap.state`: written atomically at most every five minutes when it changed, at least hourly when it did not, and on graceful shutdown; restored when the collection is built (alerts that expired meanwhile are dropped). Without it, every restart starts the alert set empty and the collection reports `degraded` ("warming up after cold start: N alerts received") for `[cap.wis2] warmup` (default `PT24H`). A snapshot older than `warmup` (the server was down that long) keeps its alerts but restarts the warm-up ("warming up after a long outage"). A WIS2-fed BUFR collection likewise keeps its report store in `<state_dir>/<collection id>.bufr.state` (gzip-compressed JSON, about 8 MB for a global SYNOP store of 270k reports), on the same schedule; restore drops reports older than `retention`. The shutdown flush encodes the whole store, about 0.25 s per 270k reports: a 7-day `retention` over the default `max_stations` of 50 000 hourly stations is about 8.4M reports, roughly 8 s and 235 MB. Docker kills a container 10 s after asking it to stop, and the server drains its open requests before it flushes, so give a large store a longer stop timeout (`stop_grace_period` in Compose, `docker stop -t <seconds>`). The collections flush side by side, so the largest store sets the time; each flush logs its duration and size at INFO (`state snapshot flushed in …`). A flush cut short keeps the previous snapshot, losing at most the last five minutes of reports. Without `state_dir`, a restart empties the store and the collection reports "warming up after cold start: N reports received" for `[bufr.wis2] warmup`, which defaults to the shorter of the collection's `retention` and `PT24H` (with a longer retention, the older part of the window is still filling when the warm-up ends; set `warmup` to the retention to wait for a full window). A reload that rebuilds either kind of collection does not go through the snapshot: the new engine takes over the replaced one's set in memory. A `data_path` BUFR source re-reads its files and needs no snapshot. A GRIB collection keeps its catalog in `<state_dir>/<collection id>.grib.state` (gzip-compressed JSON, about 1.2 MB for three runs of 290 ECMWF IFS index files): each index file's listed size and last-modified time and its parsed entries, written at most every five minutes when the catalog changed and at least hourly when it did not, by the poll, and on graceful shutdown with the other snapshots, in about 40 ms for three IFS runs. After a restart, or a reload that rebuilds the collection, its first scan lists the run prefixes as before and fetches only the index files it lists new or with another size or last-modified time, so a store refusing GETs at boot no longer leaves the collection without runs; a snapshot that is missing, corrupt, of another format version or written under another store, index format or `parameters` list is logged at INFO and the scan fetches every index file. A remote NetCDF collection keeps its variables, its grid and the files it has open in `<state_dir>/<collection id>.netcdf.state` (gzip-compressed JSON, a few kilobytes per MEPS run of 67 leads), on the same schedule. After a restart, or a reload that rebuilds the collection, it lists those files at once, without a request, so a source that answers 429 at boot no longer leaves the collection without data; field values are not kept, so a field still needs its own request to succeed. The first poll then checks the files, reads changed ones again and drops those that are gone. A snapshot written under another `data_path`, `access`, `catalog_url`, name pattern, `variables` or `member` is not used, and a collection on a curvilinear grid (2-D latitude/longitude) writes none. Resolved relative to the config file's directory; created at boot. The Docker image provides `/var/lib/meteocore` owned by its non-root user, so a named volume mounted there is writable. A failed write is a rate-limited warning, never a load error; a corrupt snapshot is a cold start. Fixed at boot: restart to change. |
| `ops_listen` | no | — | An IP address and port of its own for `/metrics`, such as `127.0.0.1:9000`. `/metrics` then answers 404 on the public port and leaves the landing page's links. `/health` answers on both, since load balancers probe the port they send traffic to. Nothing else is served there: the admin endpoints stay on the public port, behind `ADMIN_TOKEN`. The address has no authentication and sends no CORS headers: bind it to loopback or a private network, and point Prometheus at it. Unset, `/metrics` stays on the public port. `--ops-listen` wins over it. A failed bind stops the boot. Fixed at boot: a reload that changes it logs a warning; restart to change. |
| `startup_concurrency` | no | 4 | How many collections the startup load builds at once. The server serves from boot and publishes each collection once it is built, a derived collection after its sources; a source stuck for minutes holds one of these slots. More at once load a large config sooner but multiply the boot's requests to one object store and its memory peak. Must be 1–64. Read at boot. |
| `startup_readiness_grace_secs` | no | 300 | How long `GET /health?loaded`, the readiness check, waits for the startup load: 503 while collections load, then 200 once every one is built or this long after the load started with some collection ready or degraded, so one slow source cannot keep the server out of service, and a server that has built nothing is never ready. 0 waits for every collection. Read at boot. |
| `render_concurrency` | no | 2× CPUs, min 8 | Render CPU slots shared by WMS, Maps and Tiles (3D Tiles has its own pool and queue); `MC_RENDER_QUEUE_CAPACITY` defaults to 3× this. Lower it for CPU-bound deployments, raise it when renders mostly wait on remote reads. Must be 1–512. Fixed at boot: a reload cannot resize the slots and logs a warning instead; restart to change. The effective value is logged at startup and exported as `render_semaphore_total`. |

### Memory (`[memory]`)

The memory plan fits every cache and admission budget into the memory the
server may use. In `report` mode, the default, [`/admin/cache-plan`](#memory-and-caches),
the boot and reload log and `/metrics` show the size it gives each one next
to the configured size, and nothing is resized. In `auto` mode the server
applies it ([below](#auto-mode)).

| Field | Required | Default | Description |
|-------|----------|---------|-------------|
| `total_mb` | no | detected | The memory this server may use, in MiB. At least 256. Top-level `config.toml` only; a reload re-reads it. |
| `mode` | no | `report` | `report` shows the plan; `auto` also resizes every cache and budget no setting pins to its planned size, at boot and after every accepted reload. Any other value is a load error. A reload re-reads it. |
| `elastic` | no | `report` | In `auto` mode only, what [elastic memory](#auto-mode) does with memory between caches at each re-plan tick: `off` weighs nothing; `report` proposes moves and resizes nothing; `apply` makes them, kept in memory only, so a restart starts every cache at its plan. Outside `auto` nothing moves. Any other value is a load error. A reload re-reads it; leaving `apply` ends every move. |
| `[memory.caches]` | no | — | The sizes of the process-wide caches and budgets, one key each: a number of MiB pins one, `{ min, max }` bounds the plan's size. See [below](#cache-and-budget-sizes-memorycaches). A reload re-reads it and resizes in place. |

Each cache's and budget's size comes from the first of:

1. **A setting**, which pins it: a [`[memory.caches]`](#cache-and-budget-sizes-memorycaches)
   key, its deprecated `MC_…` variable, a `[server]` alias, a collection
   key, or a key it follows (`point_index_cache_mb` from
   `message_cache_mb`). Neither mode changes a pinned size, and `0` set
   this way keeps a cache off. A key set to its default pins it too.
2. **The plan**, in `auto` mode, within the bounds of a key's
   `{ min, max }`.
3. **Its built-in default**, clamped into those bounds.

The plan reads a cache no setting pins at its built-in default, never at a
size it gave it before, so the same config plans the same sizes whatever
was applied.

Without `total_mb` the total is detected, the first of:

1. **A cgroup limit, × 0.8.** cgroup v2: the smallest finite `memory.max` or
   `memory.high` of the server's cgroup and every ancestor (`max` is none).
   cgroup v1: `memory.limit_in_bytes` or `hierarchical_memory_limit`, any
   value at or above `MemTotal` being none (v1 reads "unlimited" as
   9 223 372 036 854 771 712). A hybrid host reads v2 first. Docker's
   `mem_limit`, Kubernetes `limits.memory` and systemd's `MemoryMax=` set
   one. The 20 % kept back is for the page cache of mapped local data
   (GeoTIFF, QueryData), which the cgroup also counts, and for spikes:
   crossing the limit is an OOM kill. `memory.low`, which Docker's
   `mem_reservation` and Kubernetes requests set, protects memory and does
   not limit it: the log reports it, the plan does not use it. A pod with
   requests but no limit is a host without a limit.
2. **No limit:** the smaller of half of `MemTotal` and 80 % of `MemAvailable`
   at boot, with one WARN asking for `total_mb`. macOS and Windows ask the
   system for both.

`total_mb` above a detected cgroup limit is used, with a WARN. Under
512 MiB the plan puts every cache and budget at its floor, with a WARN. The
log names the input that set the total, e.g.
`memory total 3.20 GiB (cgroup v2 memory.max 4.00 GiB × 0.8)`.

Reserves come first:

- the memory outside jemalloc (RSS less `jemalloc_resident_bytes`, at least
  512 MiB) and the heap outside the caches (the store gauges, the chunk
  ranges an Icechunk collection fetched ahead of its decodes among them,
  plus 32 MiB per collection for what has none), measured where RSS is
  read (Linux);
  elsewhere 256 MiB plus 16 MiB per collection;
- the render budget, 10 % of the total between 128 MiB and 4 GiB, and the
  largest read budget (every other budget), 5 % of the total between 64 MiB
  and 1 GiB but never above its default: reads of different engines rarely
  peak together, and the budgets' `*_reserved_peak_bytes` will tell whether
  a larger one is used. A budget set by its key or variable keeps its
  size, and one with `{ min, max }` stays within them;
- allocator slack: the caches share what is left, divided by 1.1, the pool.

The caches share the pool:

1. A cache sized by a setting (a `[memory.caches]` key, an `MC_…`
   variable, a `[server]` key, a collection key, or a key it follows)
   keeps its size. A key's `{ min, max }` is not a pin: every rule below
   applies, each size clamped into those bounds, so no planned size falls
   outside them (an unreachable cache's is its floor).
2. A cache no collection can reach gets 0: the 3D Tiles content and voxel
   caches without a `3dtiles` collection, the composite cache without an
   `odim` collection, an engine's caches without a collection of it, the MVT
   cache without a Features collection with `tiles`, a local GeoTIFF's tile
   cache and a local GRIB source's message cache.
3. The satellite scan and station-grid caches get their demand plus 15 %.
4. The working-set caches (GRIB grid and message, remote GeoTIFF tiles,
   Zarr, NetCDF) get their demand plus 15 %, else their configured size,
   between 64 MiB and 2 GiB, all of them together at most 35 % of what the
   first three leave.
5. The traffic-driven caches share what is left by weight, each between an
   eighth of its configured size and eight times it: meta-tiles 45, PVOL
   pixels 25 (on top of its pre-warm floor), GeoTIFF decoded chunks 15,
   ODIM composites 10, rendered images, MVT, 3D Tiles content and voxel
   grids 5 each. The other caches keep their size.
6. While the total allows, no cache gets less than its configured size.
7. When it does not, caches are cut toward their floors in this order until
   they fit: those idle over the last hour, the traffic-driven ones (the
   lowest weight first), the working sets (one cut below 64 MiB or four of
   its fields goes to its floor, 0 for one that is off today), the budgets
   (to 128 and 64 MiB), and the demand caches last, below which an engine
   degrades. What still does not
   fit is the shortfall, never a load error. One WARN block per boot or
   reload gives the total and its source, the demand, floors and pins, each
   cut (configured → planned) and the collections with the largest demand;
   on a host without a limit it asks for `total_mb`.

The plan fits each cache's expected use into the pool: its demand, or what
it holds when that is more, for a cache whose demand is known, else its
planned size. The planned sizes can sum to more, as configured sizes do
today: a cache allocates only as it fills.

| Where it runs | Total with nothing set | Pool |
|---------------|------------------------|------|
| Container with a 4 GiB limit, 10 collections | 3.20 GiB (cgroup × 0.8) | 2.10 GiB: render budget 327 MiB, read budget 163 MiB |
| Laptop, 16 GiB with 6 GiB available, 5 collections | min(8, 4.8) = 4.80 GiB | 3.41 GiB |
| Small VM, 2 GiB, one local radar | 1.00 GiB | 509 MiB: render 128 MiB, read 64 MiB, caches at their floors plus a share |
| Shared 62 GiB host, ~48 GiB available, 79 collections | min(31, 38) = 31 GiB, with the WARN | ~21.5 GiB |
| Dedicated 128 GiB server, 40 collections | 64 GiB until `total_mb` is set | ~53 GiB: budgets at their 4 GiB and 1 GiB ceilings |

Worked example: the container, with two GRIB sources, a satellite
collection, a PVOL site, NetCDF and local GeoTIFF radars. 256 MiB plus
16 MiB for each of its ten collections is 0.41 GiB outside the caches; with
the 327 MiB render budget, a 163 MiB read budget and 0.21 GiB of slack, the
caches share 2.10 GiB. The 3D Tiles, composite, MVT and station-frame
caches and the Zarr read budget plan 0: no collection reaches them. The
satellite scans keep their 1 GiB, 650 MiB of it expected. The rest do not
fit at their configured sizes, so the plan cuts: the meta-tile and PVOL
pixel caches to 128 MiB, rendered images to 32 MiB and decoded GeoTIFF
chunks to 64 MiB, then the GRIB grid and NetCDF caches to 102–153 MiB. The
WARN block lists each cut; `total_mb`, or a larger limit, gives them back.

#### Auto mode

With `mode = "auto"` the plan is applied where it is fitted: at boot, once
the engines are built, and after every accepted reload, including the
recovery loop's. Each cache and budget no setting pins is resized in place
to its planned size, keeping the entries that fit, while requests go on
reading it. The plan only gives a cache a size it can take now, and counts
what it cannot take away yet:

- **A warm cache gives up at most 25 % of what it holds at once.** Warm
  means it holds more than its planned size, so a shrink to it would evict
  entries requests may still ask for. The plan holds it at what it holds
  less a quarter, in whole MiB; each later reload takes it a quarter
  further, until its planned size. A cache holding no more than its
  planned size goes there at once, and a growth is never held back.
- **A shrink stops in place** where a sharded cache's shards still hold 32
  entries each (about 500 MiB for a meta-tile cache built at 1 GiB, by CPU
  count), where a GRIB grid or message cache's hot share still holds a 0.1°
  field (its build size, 256 MiB by default), and at the 8 MiB the NetCDF
  metadata block cache needs. The plan never gives a cache less than that.
  A restart does not help: it builds the same caches at the same default
  sizes, with the same shards and hot shares, so the floors come back. To
  go lower, pin the size with its key, so the cache is built small: a
  changed collection key or `[server]`/`[memory.caches]` render cache key
  rebuilds it at once, a process-wide cache's `[memory.caches]` key at
  the next restart (a reload resizes it in place). On a small host with
  many CPUs, pin the meta-tile, PVOL pixel and GRIB grid caches this way.
- **What a held cache keeps, the plan counts**, by how long the hold
  lasts:
  - A shrink stopped in place lasts as long as the cache was built that
    way, a restart included, so it counts as a pin: everything else is cut around it in the order above, the
    budgets toward 128 and 64 MiB and the demand caches last, and the
    plan still fits where the total allows.
  - A warm cache's hold passes with the next reloads: the other
    traffic-driven and working-set caches give way, down to their floors,
    but the budgets and the demand caches keep their sizes, so a passing
    hold never slashes the render budget or a satellite cache's scans.
    What does not fit is the shortfall, with its WARN, until a later
    reload lets the cache shrink further.

  The capacity above the plan without holds is
  `memory_plan_unapplied_bytes`.
- **A reload leaves a reused cache no setting pins at its size**: the plan
  fitted after the reload moves it. The render caches, and a reused GRIB or
  GeoTIFF engine's caches, take only the sizes their keys pin.
- **What no collection can reach** keeps its size: an empty cache costs
  nothing. One still holding entries no collection can read drops them and
  keeps its capacity, hot share and ghost ring; it never goes through 0,
  which would reset both until a restart. A budget no collection can reach
  keeps its size.
- **A cache off by default stays off**: a GRIB source's message cache with
  `message_cache_mb` unset plans 0 and counts nothing. Only its key turns
  it on.
- **The budgets take their scaled sizes**: the render budget 10 % of the
  total between 128 MiB and 4 GiB, each read budget 5 % between 64 MiB and
  its default. Under a total of about 10 GiB the render budget falls below
  its 1 GiB default: 819 MiB at 8 GiB, 128 MiB on a 2 GiB VM, about
  4.2 Mpx at 32 bytes a pixel, below the 4–6 Mpx frames clients often ask
  for. A larger frame is a 503 on every retry. Set `[memory.caches]
  render_budget` to pin it, or a `{ min, max }` to keep it in a range.
- A GRIB source's grid cache is sized from its fields: a 0.1° source,
  sixteen 25 MiB fields plus 15 %, gets 456 MiB, while a 0.25° source keeps
  its 256 MiB default, which holds sixteen of its 4 MiB fields. The cache is
  one shard at any size, so it has the layout of a cache built at its
  grant.
- The plan sees the demands the engines have published when it is fitted.
  One an engine publishes later, from a poll after boot, is applied by the
  next [re-plan tick](#re-plan-tick-and-pressure-valve), within 5 minutes.
- `/admin/cache-plan` gives each size the plan set the `source`
  `plan:auto`, with `configured_bytes` beside `capacity_bytes`, and
  `plan.changes` lists what the last boot or reload resized or cleared, and
  `plan.unapplied_bytes`. The log has one INFO block of the changes,
  old → new; `cache_size_source` on `/metrics` reads `plan:auto` too.
- Back in `report` mode, a reload gives each size the plan set its
  configured size again.

#### Re-plan tick and pressure valve

In `auto` mode with a total, one background task, the memory governor,
keeps the plan applied between reloads (#1315). It never runs while a
reload does: a step a reload holds the reload lock through is skipped.

- **Re-plan tick, every 5 minutes** after the last fit, a boot's or a
  reload's included (a radar recovery pass's is not): the plan is fitted
  again with the demands the engines publish now (PVOL sites found by
  polling, satellite windows filling over the first hour). A grant is
  applied only when it moves a capacity by more than 10 % and 64 MiB, so
  demand that jitters moves nothing; a warm cache gives up at most a
  quarter of what it holds per tick, and no shrink goes below what the
  cache takes in place. A cache under about 640 MiB therefore follows
  only reloads: no grant moves it 10 % without also moving it 64 MiB. A
  resize that stops short is not tried again until its capacity, grant,
  in-place least or ceiling moves. Every change is logged at INFO with its
  reason; the plan's WARN block only when what it cuts, or whether it
  falls short, changes.
- **Pressure valve**, with `[memory] total_mb` or a cgroup limit only, not
  on a total taken from a shared host's memory. It reads jemalloc's
  resident bytes every 15 seconds (`jemalloc_resident_bytes`):
  - above the total for a minute, with `[memory] elastic = "apply"`, the
    caches give back what elastic memory lent them first (below); unless
    that covers the excess, every other flexible cache is lowered to 90 %
    of what it holds, never below the plan's floor for it (a range's
    `min` included) nor what it takes in place, and keeps the size it
    reached as a ceiling; every arena's dirty pages are purged, and a WARN
    names each cache. A cache that refuses its shrink in place keeps its
    size and no ceiling, and the WARN names it: a shrink in place stops
    where each shard still holds its minimum of entries, and a restart
    reaches the size. While the process stays above the total it acts
    again each minute: a relief that lowers other caches than the last
    WARNs, one lowering the same again logs at INFO. When it can lower
    nothing, every flexible cache at its floor or refusing, it counts
    nothing, purges at most every 10 minutes and WARNs at most every 30,
    or when other caches refuse, that the process is still over (resident
    against the total);
  - under 90 % of the total for 10 minutes, the ceilings are raised by 5 %
    of the cache's grant every 5 minutes, until each is back at the plan.
    The raises keep their own clock, so no reload or other fit puts them
    off. Between 90 % and the total it holds still, so a restore does not
    push the process straight back over;
  - it never lowers a cache its engines fill ahead of requests (satellite
    scans, PVOL pixels, station grids: below that they re-download in a
    loop) nor an admission budget, which rejects or queues already.
- A pin, by `[memory.caches]`, a variable or a collection key, is never
  moved; a range moves only within its bounds. Every size the governor
  sets is the plan's: back in `report` mode it is given back.
- A reload fits and applies the plan itself and keeps the valve's
  ceilings and timers, which are about the process's memory, not its
  config; it restarts the 5 minutes to the next tick. A ceiling never
  takes a cache below the plan's floor or its range's `min`: one below
  them is raised to them, so a restore steps up from there. A reload that
  pins a lowered cache or gives it other bounds drops its ceiling.
  Report mode drops every ceiling; so does a config whose total no longer
  holds the valve (a total from the host), and the next tick then gives
  those caches their grant.
- A reload request that finds the reload lock held waits up to 2 seconds
  for it, past a governor step or a recovery pass, before answering 409.
- `cache_plan_changes_total{cache}` counts every size change: the plan's
  at boot and on reload, the tick's, the valve's, `[memory.caches]`'s and
  a reload's resize of a cache by its setting (`[server]
  metatile_cache_mb`, a GRIB or GeoTIFF collection's own);
  `memory_pressure_actions_total{action}` counts the valve's `relieve`,
  `purge` and `restore`. `/admin/cache-plan` has a `governor` object: the
  last tick and its changes, and the valve's state (`resident_bytes`,
  `total_bytes`, `state` over, under or normal, how long), its ceilings
  and its last relief and restore. The dashboard's Memory governor panel
  shows both counters, and a Memory pressure annotation marks each relief.
- **Elastic memory** (#1314), set by `[memory] elastic`: each re-plan tick
  also weighs each cache the plan sizes from its last hour, after the tick
  has set its sizes, and moves memory from the caches where it serves
  least to those where more would save the most fill time. Only in
  `mode = "auto"`; in any other mode nothing moves:
  - `off`: it weighs nothing and proposes nothing;
  - `report`, the default: it proposes the moves and **applies nothing**:
    they are logged at INFO (again only when they change), shown and
    listed;
  - `apply`: it makes them, each logged at INFO with its reason, and books
    each in a ledger of loans.

  Its rules:
  - a borrower's value is what a MiB more saves, on average, at the best
    of the ring's depths (1.5, 2 or 3 × its size: the ghost hits within it
    times its miss cost, over its MiB), so a cache past an LRU cliff, whose
    misses come back only at 2 ×, counts. It borrows with at least 10
    ghost hits in its window at that depth, fills timed in the window (one
    with ghost hits and no fill is failing its refills, or not timing
    them), and room under its ceiling, the most its plan rule gives it: 8 ×
    its size today for a traffic-driven cache, `WORKING_SET_MAX` (2 GiB) or
    its size today if larger for a working set, its demand + 15 % for a
    demand cache, never past a range's `max`;
  - a lender's value is the higher of that and what a MiB of it serves:
    its hits times its miss cost over its capacity, from its mean fill
    since it was built when the window timed none. A cache nobody reads
    serves nothing and lends first; one that holds its working set serves
    plenty, and keeps it. It lends down to its floor: the plan's floor for
    it, its range's `min`, what it shrinks to in place and its keep floor
    (below);
  - **a cache its engines fill ahead of its reads neither lends nor
    decays**: a demand cache (satellite scans, station grids), one with a
    floor or a demand filled ahead (the PVOL pixels), and one marked
    filled ahead of reads (`prewarmed` in `/admin/cache-plan`): the COG
    tiles, a GRIB message cache with the pre-warm or a map's read-ahead
    (`read_ahead`, on by default), and the NetCDF chunk cache once a
    collection sets `prewarm_variables`. Its keep floor covers a first
    view, not what its engines fill (a GRIB source's pre-warm is a share
    of its message cache's capacity, so a decay would cut the next run's):
    only a tier-2 reclaim takes from it, above that floor;
  - a cache filled ahead of reads that tier 2 took from (below), read
    again, first takes that back from its borrower, 5 % of its grant a
    tick, the restore's pace, with no ghost hits needed (a pre-warmed
    cache rarely misses), the borrower shedding as much;
  - a cache read again (no longer idle) then takes back what it lent the
    pool, its decays and its share of a valve take-back, at the same pace
    and never more than it is owed in all, while the process holds under
    90 % of its total; both stop while a valve take-back holds borrowing
    off;
  - then a cache below its grant, its fair share, that passes the
    borrowing gate takes back what it lent, never more: a cache below its
    grant with nothing lent waits for the tick to grow it. It takes it
    from what a borrower holds, the lowest-valued
    borrower first, at an even ratio: while its value is at least what the
    borrower's bytes serve, up to its grant. With no borrower left to take
    from, it takes the pool's free headroom while caches may borrow, and
    only then, at the same ratio, from an idle cache its engines fill ahead
    of reads (pre-warmed COG tiles, GRIB messages, PVOL pixels, satellite
    scans), what that cache holds above its floor: tier 2. Each cache makes
    one move a tick, a return or recall included;
  - then borrowers borrow, the most valuable first: from the pool's free
    headroom (the pool less the plan's expected use), which is worth
    nothing where it is, and otherwise from a cache, only where the
    borrower's value is at least twice the lender's, so values between
    half and twice each other move nothing either way. No borrowing while
    the process holds 90 % of its total or more;
  - under `apply`, an idle cache (under 60 lookups an hour) that moved
    nothing gives the pool what it does not hold: down to what it holds
    plus 10 %, or its floor if higher, by at most half a step and 5 % of
    its capacity a tick, slower than a busy cache grows. What it borrowed
    goes first, its lenders' share becoming their loans to the pool, which
    they take back once read again;
  - no cache lends, decays or is taken from below its **keep floor**, the
    least a first view of a quiet collection needs, the largest of:
    - 64 MiB for the meta-tile, rendered-image and vector-tile caches;
    - its demand for a demand cache (satellite scans, station grids), and
      a floor its engines publish as its demand (the PVOL pixels: two
      pre-warms);
    - what its engines publish, where their facts change, weighed as the
      cache weighs its entries: a remote GeoTIFF collection, the tiles
      its pre-warm holds of the newest frame, sized from the tile cache's
      configured size, at most 32 MiB; a GRIB source, the message of its
      default parameter at the default time of the newest run (its
      point-index cache keeps its size, so it needs no floor); a
      remote NetCDF collection, its first variable's field at the default
      time of the newest run, as stored uncompressed, at least its
      compressed chunks or an OPeNDAP reply of it; a Zarr store, its first
      variable's chunks at that time, at their decoded size, in its object
      or Icechunk payload cache. The NetCDF and Zarr floors are an upper
      bound on purpose: compressed sizes are not known before a read. No
      decoded grids; the QueryData caches and the stores keep none;
    - after a day without a lookup, the smaller floor the engines publish
      for it: one coarse overview of imagery (the newest frame's coarsest
      level), none for a forecast's field;
  - a move is max(64 MiB, 1 % of the pool), at most a tenth of either
    cache, at most four reclaims and borrows a tick, each cache in one,
    and never lifts the plan's expected use past its pool: lending
    capacity a working-set cache does not use to one that fills all it
    gets would put the process over its total, and the pressure valve
    would take it back. The headroom counts each cache at the larger of
    its capacity and its grant plus its offset, so a cache the tick left
    above its target is counted where it is;
  - a cache without a ghost ring, or that never timed a fill, neither
    borrows nor lends; nor a pinned one, nor one no collection reaches;
  - nothing while the pressure valve holds: over the total, or a ceiling
    of its still in force.

  The ledger holds each move as a loan from its lender, a cache or the
  pool, to its borrower. A cache's offset, what it borrowed less what it
  lent, is what the re-plan tick and a reload's plan add to its grant,
  within its floor and ceiling, so the tick holds a moved cache where it
  moved instead of pulling it back. A reload that pins, re-bounds or
  resizes a cache ends its loans, and so does one that rebuilds or removes
  its collection: its counterparts shed exactly those bytes, so what
  caches borrowed always equals what caches and the pool lent. Each tick,
  and each reload's plan before it applies its grants, holds every offset
  within its cache's floor, its keep floor included as far as its grant
  reaches, and its ceiling, and the loans' expected use within the pool,
  the lowest-valued counterparts giving way first: a cache whose keep
  floor grows past what it has left gets back what it lent. A cache with
  loans is held to its grant plus its offset exactly, past the tick's
  10 % and 64 MiB dead band, so what a shed takes off reaches it. A move
  whose lender cannot grow back what the borrower did not take books that
  part as the lender's loan to the pool. The ledger is in memory only: a
  restart starts every cache at its plan.

  Under pressure, the valve first takes back what caches borrowed, only
  as much as the excess: each borrower, the lowest-valued first, shrinks
  by the part of the excess still uncovered, in whole MiB, plus whatever
  capacity it holds nothing in, at most what it borrowed and never below
  its keep floor, and gives that
  back, the part it borrowed from the pool first, its lenders' share
  becoming their loans to the pool, so they stay where they are. A
  borrower whose shrink in place is refused gives back nothing, keeps its
  loans and is named. Only when the take-back does not cover the excess
  does the valve lower the other caches to 90 % of what they hold, ending
  their loans: that relief keeps the plan's own floors, not the keep
  floors, the one deliberate exception to them, since the process's safety
  comes first. After a take-back no cache borrows until the process has
  been under 90 % of its total for the restore's 10 minutes; the restore
  climbs to each lowered cache's planned size, and elastic memory borrows
  above it again only by its steps, once every ceiling is lifted.

  Leaving `apply` on a reload ends every loan, and the reload's plan gives
  each cache its grant; a later `apply` starts from an empty ledger.

  `cache_elastic_proposed_bytes{cache,role}` shows what the last tick's
  moves took or would take from (`lend`, `repay`, `prewarmed` for tier 2,
  `decay`) or give to (`borrow`, `reclaim`, `return`) each cache;
  `cache_elastic_offset_bytes{cache,role}` what each cache's loans add up
  to, `borrowed` and `lent`; `cache_keep_bytes{cache,collection}` each
  cache's keep floor; and
  `cache_elastic_moves_total{cache,role,mode}` counts the moves: in `mode`
  `report` a move that recurs tick after tick once, `applied` each time,
  and the valve's `give_back`. Per-collection caches share their `cache`
  label: `/admin/cache-plan` has the setting as `governor.elastic_mode`
  and the last tick as `governor.elastic`, with each collection's: its
  `moves` (kind, `reclaim_prewarmed` for tier 2, `recall` for a tier-2
  lender taking it back, borrower, lender, bytes,
  the borrower's value and its depth, the lender's value), every cache it
  weighed (capacity, grant, offset, floor, keep floor, ceiling, used,
  idle, filled ahead, ghost hits, depth, both values, whether it borrows
  and lends, what it lent the pool), the headroom of the pool, whether it
  may borrow and return, and the `ledger`'s `loans` and `offsets`. Every
  cache there also has its `keep_bytes`, the keep its engines publish
  (`keep`: `bytes`, `quiet_bytes`, `rule` and each collection's part with
  its inputs), and `quiet_secs`, how long it has gone without a lookup.
  The dashboard's Elastic memory panels show them.

A key set to exactly its default (`metatile = 1024`, `[grib]
grid_cache_mb = 256`) pins it like any other value. An `MC_…` variable
set to something that is not a whole number of MB (`2G`) keeps its cache
or budget at its default, pinned, and the plan log warns.

Worked example: `total_mb = 8192` and one local GeoTIFF radar served over
WMS and EDR, the baseline estimated. The render budget is 819 MiB, the
read budget 409 MiB and the caches share 5.94 GiB. At boot `auto` resizes
the render budget from 1024 to 819 MiB, the EDR response and GeoTIFF
decode budgets to 409 MiB, and the traffic-driven caches to their shares
by weight of what the solid-image memo leaves: meta-tiles 1024 → 4190 MiB,
rendered images 256 → 465 MiB, decoded GeoTIFF chunks 512 → 1396 MiB. The
radar's tile cache stays empty (local files), and the caches of the
engines without a collection keep their sizes: none holds anything.

A reload that adds a Zarr collection with `cache_mb = 4096` pins 4 GiB of
the pool. Without holds, the plan would give the meta-tile cache 1173 MiB.
Holding about 3.7 GiB of tiles, it keeps all but a quarter of them, and the
other two traffic-driven caches give way to their in-place floors (the
figures depend on the CPU count):

```
Memory plan applied ([memory] mode = "auto"): 4 of 4 sizes changed; 1656 MiB above the plan until later reloads
  metatile_cache 4190 MiB → 2829 MiB (held: a warm cache gives up at most 25 % of what it holds at once; toward 1173 MiB)
  rendered_cache 465 MiB → 117 MiB (cut: traffic)
  geotiff_decoded_chunk_cache 1396 MiB → 497 MiB (cut: traffic)
  zarr_read 1024 MiB → 409 MiB (scaled to the total)
```

The budgets keep their sizes, so the plan falls 1.6 GiB short, and says so
in its WARN block. While the meta-tile cache stays full, the next reloads
take it to 2122, 1592, 1194 and 1173 MiB, and the others grow back. The
Zarr object cache keeps its pinned 4096 MiB.

#### Cache and budget sizes (`[memory.caches]`)

`[memory.caches]` is the one home for the sizes of the process-wide caches
and admission budgets (#1313): one key each, named after its `/metrics`
family without the `_cache` suffix. Top-level `config.toml` only, like
`[memory]`; in a collection file it is a load error, and so is an unknown
key, which the error names with the valid ones.

```toml
[memory.caches]
metatile = 8192                          # MiB: pinned, the plan leaves it alone
pvol_pixel = { min = 2048, max = 8192 }  # left to the plan within a floor and a ceiling
render_budget = 4096
```

- **A number** of MiB pins the size, in both modes. `0` disables a cache.
- **`{ min = …, max = … }`** leaves the size to the plan, never below
  `min` nor above `max`: in `auto` the plan's size clamped into them, in
  `report` the default clamped into them. Both must be at least 1 (a
  range from 0 could leave a cache off by default off for good; write `0`
  to disable one) and `min` may not be above `max`. `/admin/cache-plan` shows the bounds as
  each entry's `floor_bytes` and `ceiling_bytes`, the log block as
  `(floor …, ceiling …)`, and the source as `bounds:[memory.caches] <key>`
  while the plan has not sized it.
- **Precedence**, per cache: `[memory.caches]`, then its deprecated
  variable, then its `[server]` alias, then the plan's size in `auto`, then
  its default. A cache set in two places logs one WARN naming the place
  that sizes it and those ignored.
- **A reload** re-reads the keys and resizes each cache or budget whose
  size changed in place, keeping what fits; one whose key is removed goes
  back to its variable's size, else its default. A cache built after the
  config was read, at boot or later, is built at its key's size. A shrink
  in place stops where the cache's shards still hold 32 entries each, with
  a WARN: a restart builds it at its key's size. The collections the
  reload builds are checked against the sizes it gives (a station grid
  against `station_grid` and `station_grid_compute`), so the reload that
  raises a key loads a collection the old size failed. One that lowers
  them builds again, and fails, only the live station grids the new sizes
  no longer hold, with their dependents; the others keep their engines. A
  rejected reload changes no size.
- **Back in `report` mode** each cache a key sized takes the size the
  key gives it, whatever `auto` left it at.
- `/admin/cache-plan`, the plan log block and `cache_size_source` on
  `/metrics` name the key as the source: `config:[memory.caches] metatile`.
- The per-collection size keys (`[geotiff] tile_cache_mb`, `[grib]
  grid_cache_mb`, `message_cache_mb` and `point_index_cache_mb`, `[zarr]
  cache_mb`, `[zarr.icechunk] decoded_cache_mb`) take the same two forms,
  per collection. Unset, a cache is the plan's to size in `auto` and at its
  default in `report`; set, even to its default, the key is its source.

| Key | Default (MiB) | Deprecated variable or alias | What it sizes |
|-----|---------------|------------------------------|---------------|
| `geotiff_decoded_chunk` | `512` | `MC_GEOTIFF_DECODED_CHUNK_CACHE_MB` | GeoTIFF decoded-chunk cache for local and remote sources. `0` disables. |
| `lightning_strike` | `32` | `MC_LIGHTNING_STRIKE_CACHE_MB` | The strike windows of the PostGIS lightning layer (events shape), shared by every such collection. `0` disables retention. |
| `metatile` | `1024` | `[server] metatile_cache_mb` (alias) | The EPSG:3857/3067/3035 meta-tile cache WMS renders through. `0` disables meta-tiling: projected GetMap renders directly. See `[server] metatile_cache_mb`. |
| `netcdf_block` | `64` | `MC_NETCDF_BLOCK_CACHE_MB` | 64 KiB metadata blocks of remote NetCDF files, shared by every NetCDF collection: what the reader parses when it opens a file (its first 1 MiB) and the blocks of the chunk indexes. At least 8: without it every metadata read would be a request. |
| `netcdf_chunk` | `512` | `MC_NETCDF_CHUNK_CACHE_MB` | Compressed chunks of remote NetCDF files read by range (~1.5 MB per MEPS field, about 340 fields), and the OPeNDAP replies of fields read through OPeNDAP (~4.06 MB per MEPS field, uncompressed) and of the windows EDR queries read (428 bytes at a point), shared by every NetCDF collection. A field drawn again after its decoded copy was evicted is decoded from here without a request. `0` disables retention. |
| `netcdf_field` | `256` | `MC_NETCDF_FIELD_CACHE_MB` | NetCDF decoded fields (`f32`, ~4 MB per MEPS field), shared by every NetCDF collection. Concurrent renders of one field decode it once. `0` disables retention. [`/admin/cache-plan`](#memory-and-caches) reports 16 fields of each collection's grid as the cache's demand. |
| `odim_composite` | `2048` | `MC_ODIM_COMPOSITE_CACHE_MB` | ODIM decoded-composite (COMP) cache. `0` disables. |
| `pvol_cell_set` | `64` | `MC_PVOL_CELL_SET_CACHE_MB` | Per-volume storm-cell segmentations, shared by every PVOL collection. `0` disables retention: every request segments again. |
| `pvol_pixel` | `1024` | `MC_PVOL_PIXEL_CACHE_MB` | PVOL per-moment decoded-pixel cache. `0` disables. Half of it holds pre-warmed moments not yet read, so it needs at least twice what the pre-warm puts there. [`/admin/cache-plan`](#memory-and-caches) reports that floor, computed from the sources' catalogs, and the server logs a WARN naming the sites, volumes, sweeps, quantities and sweep size when the cache is below it. Requests need room above the floor. |
| `pvol_voxel_grid` | `512` | `MC_PVOL_VOXEL_GRID_CACHE_MB` | PVOL polar-resampled voxel-grid cache. `0` disables. |
| `rendered` | `256` | `[server] rendered_cache_mb` (alias) | The encoded images WMS, Maps and Tiles serve again on a repeated request. `0` disables it. See `[server] rendered_cache_mb`. |
| `satellite_frame` | `1024` | `MC_SATELLITE_FRAME_CACHE_MB` | Satellite scans held in memory (the compressed NetCDF file plus its overview, ~30 MB per 2 km full disk), shared by every satellite collection. It must hold the scans in the `time_window` of **all** satellite collections together: [`/admin/cache-plan`](#memory-and-caches) reports that total as the cache's demand and suggests a size (see [Satellite](#satellite)). While they fit, a poll downloads back any in-window scan evicted here; when they do not, the server logs one WARN naming each collection's window, and requests download the missing scans themselves. |
| `satellite_strip` | `256` | `MC_SATELLITE_STRIP_CACHE_MB` | Satellite decoded blocks (GOES-R: strips of 24 full-width rows, ~260 KB each at 2 km; GMGSI: 793 × 1322 chunks, ~2 MB each). |
| `station_frame` | `32` | `MC_STATION_FRAME_CACHE_MB` | Station symbol frames, about 32 bytes a station, shared by every station layer (CSV, BUFR, PostGIS). |
| `station_grid` | `256` | `MC_STATION_GRID_CACHE_MB` | Station-grid analyses held in memory (`f32`, 4 bytes per cell, plus 48 bytes per station for its leave-one-out residual), shared by every station-grid collection. One grid per collection, parameter, analysis time and content version; a collection whose one grid, with its terrain and land/sea mask, does not fit fails at load. [`/admin/cache-plan`](#memory-and-caches) reports what the grids every collection computes ahead need, and the terrain and mask beside them. |
| `tiles3d_content` | `512` | `MC_3DTILES_CONTENT_CACHE_MB` | 3D Tiles encoded-content cache. `0` disables. |
| `vector_tile` | `128` | — | The encoded Mapbox vector tiles of Features collections served as Tiles. |
| `edr_response` | `512` | `MC_EDR_RESPONSE_MEMORY_MB` | Process-wide admission budget for EDR response bodies: CoverageJSON, GeoJSON, CSV, HTML, `items` and `/locations`. Each buffer is reserved before it is allocated and stays charged until the client has read the body or disconnected. A body that does not fit is 503 + Retry-After at once. Size it for the largest bodies in flight: an area answer fills the 1 M-value budget at native resolution even at one timestep, about 9 MB of CoverageJSON and two to three times that as HTML, so the default holds about 57 such bodies still being delivered, to slow clients say, against about 860 when areas were capped at 256 × 256 cells; while they last every other EDR body is a 503. Raise it where clients fetch whole-domain areas. Replaces `MC_EDR_LOCATIONS_MEMORY_MB`, which is ignored with a warning. |
| `features_response` | `512` | `MC_FEATURES_RESPONSE_MEMORY_MB` | Process-wide admission budget for Features `/items` and `/items/{featureId}` bodies, GeoJSON and HTML. What a page holds while it is encoded is estimated from its vertices and properties, about 270 bytes a vertex as GeoJSON, and reserved before anything is built; the body then stays charged its own length until the client has read it. A page that does not fit now is 503 + Retry-After, one larger than the whole budget a 400 asking for a smaller `limit`. The default admits a page of about two million vertices. Raise it for collections with very detailed polygons. |
| `geotiff_decode` | `1024` | `MC_GEOTIFF_DECODE_MEMORY_MB` | Admission budget for transient GeoTIFF tile decoding, shared by every GeoTIFF collection: charged per source tile fetched or decoded, and for a map's source pixels past 16 per output pixel, at 8 bytes each (1 for a local 8-bit file with a nodata value): zoomed-out views of files without overviews, up to 512 MB each. Past the budget a request is a 503 in every API. |
| `netcdf_read` | `1024` | `MC_NETCDF_READ_MEMORY_MB` | Process-wide admission budget for NetCDF field reads in progress: a cold field read reserves three times its decoded chunk plus three times its compressed chunk (~24 MB for MEPS); cache hits and readers waiting for another's read reserve nothing. A read that does not fit fails at once with 503. |
| `pvol_read` | `1024` | `MC_PVOL_READ_MEMORY_MB` | Process-wide admission budget for the polar-volume reads of EDR queries and WMS GetFeatureInfo. Before a volume's file is read, the query reserves the bytes it fetches (its moments' byte ranges, else the whole file) until they are decoded, and the moments it decodes, at four bytes a sample, until it moves on to the next volume; moments already in the pixel cache cost nothing. A query reading volumes ahead reserves each one's file and moments when its download starts, holds at most four, and reads no further ahead than the budget has room for. A profile of every quantity of a 41 MB FMI volume reserves about 196 MB. A volume that does not fit is a 503 at once. It also counts the ODIM composite reads an EDR query runs beside its first: each reserves its file and about 1.25 × its decoded grid until the composite is cached, in the half of the budget a PVOL walk does not need, and one that finds no room waits for the query's first read to end instead of failing. Map, 3D Tiles and storm-cell reads are not counted. |
| `render_budget` | `1024` | `MC_RENDER_MEMORY_MB` | Process-wide transient raster render admission budget, shared by WMS/Maps/Tiles and retained across reloads. Estimate: 32 bytes/output pixel. Temporary exhaustion waits in the bounded render queue within the same deadline; requests larger than the budget, full queues, and expired waits return 503 + Retry-After; 0 rejects uncached renders. Source decoding and resident caches are separate budgets. See [Sizing render memory](#sizing-render-memory-on-larger-hosts). |
| `satellite_read` | `1024` | `MC_SATELLITE_READ_MEMORY_MB` | Admission budget for satellite scans being downloaded and decoded, shared by every satellite collection: twice the scan's listed file size, plus 120 MB for a GMGSI mosaic's coordinate arrays, until the scan is decoded. A request that must download an evicted scan and does not fit is a 503 in every API. The polls hold at most half of it: a new scan waits up to 10 s for room, then for the next poll. |
| `station_grid_compute` | `512` | `MC_STATION_GRID_MEMORY_MB` | Admission budget for station-grid analyses being computed: each reserves its grid plus 4 MiB before it is queued. A request that does not fit is a 503 at once; the background pre-compute takes only what leaves half the budget to requests. A collection whose one analysis needs more than half fails at load. |
| `zarr_read` | `1024` | `MC_ZARR_READ_MEMORY_MB` | Process-wide Zarr/Icechunk source-read admission budget, additional to output and cache budgets. Reserves source windows and conversion buffers before reads; cold chunks reserve decode workspace with encoded/codec headroom, and Icechunk hits their pinned decoded-cache buffers. An Icechunk read decodes a second chunk at once only while half the budget stays free. Source reservations last through sampling, chunk reservations through copying. Encoded allowances last through retrieval. Oversized or competing reads fail immediately with 503; `0` rejects on-grid data reads. |

The variables are deprecated since 0.16.0: until 0.18.0 they still size
their caches, with one WARN each at boot naming the key to set instead;
from 0.18.0 they are ignored, still with a WARN, so an upgrade never
changes a size silently. The
`[server]` keys stay as aliases. The solid-image memo (32 MiB) has no key.

### Collection Config Fields

| Field | Required | Default | Description |
|-------|----------|---------|-------------|
| `id` | yes | — | Unique collection identifier, used in URL paths and WMS layer names. Prefer `A–Z a–z 0–9 - . _ ~`: any other character loads with a WARN and is percent-encoded in every link. `/`, a control character, or an id of only `.` or `..` is a load error |
| `title` | yes | — | Human-readable collection title |
| `description` | yes | — | Collection description |
| `data_path` | yes* | — | Path to data file (CSV, GeoJSON) or directory (GeoTIFF) |
| `apis` | no | `["edr"]` | Which APIs expose this collection: `"edr"`, `"features"`, `"maps"`, `"tiles"`, `"wms"`, `"3dtiles"` |
| `engine_type` | no | `"csv"` | Data engine: `"csv"`, `"geojson"`, `"geotiff"`, `"grib"`, `"odim"` (radar composite), `"odim-volume"` (radar polar volumes), `"querydata"`, `"zarr"`, `"postgis"`, `"satellite"`, `"netcdf"`, `"station-grid"` (station observations gridded on the fly), `"period"` (rolling-window statistics such as rain accumulation) |
| `keywords` | no | — | Array of discovery keyword strings, e.g. `["radar", "reflectivity"]`. Surfaced in collection JSON, WMS capabilities, and matched by `/collections?q=`. |
| `license` | no | — | `[collections.license]` table with `title` (required — SPDX id or human name), optional `url` and optional `type`, the media type `url` serves (default `text/html`; only with `url`). When `url` is omitted and `title` is an SPDX id, the URL is synthesized from `https://spdx.org/licenses/<id>.html`. The `rel="license"` link carries the `type`. |
| `attribution` | no | — | `[collections.attribution]` table naming the data provider to credit, who need not be you: `title` (required) and an optional http(s) `url`, the provider's page. Served as `attribution` with `attributionMediaType` in collection JSON, before the licence in the WMS `<Attribution>`, and as "Data: …" on the HTML pages and their maps. Keep the terms in `license`. |
| `discovery` | no | — | `[collections.discovery]` table: `wis2_topic`, a WIS2 topic served as the collection's `themes`, and `wcmp2_record`, a WCMP2 record id linked as `describedby`. See [Discovery](#discovery-wis2-topics-and-wcmp2-records). |
| `wms` | no | — | WMS rendering config. Required when `apis` contains `"wms"`. |
| `csv` | no | — | `engine_type = "csv"` only: `[collections.csv.map]`, the [station symbol layers](#station-symbol-layers). Any other key is a load error. |
| `derive_wind` | no | on | `grib`, `querydata`, `zarr` and `netcdf` only: serve wind speed and direction derived from u/v components (see [Derived wind](#derived-wind-speed-and-direction)). `false` opts out; the key on any other engine type is a load error. |
| `derive_geopotential_height` | no | on | `grib`, `zarr` and `netcdf` only: serve geopotential height derived from geopotential where the collection has none at that level (see [Derived geopotential height](#derived-geopotential-height)). `false` opts out; the key on any other engine type is a load error. |
| `derive_humidity` | no | on | `grib`, `querydata`, `zarr` and `netcdf` only: serve relative humidity and dew point derived from their ingredients where the collection has none at that level (see [Derived relative humidity and dew point](#derived-relative-humidity-and-dew-point)). `false` opts out; the key on any other engine type is a load error. |
| `allow_insecure_http` | no | `false` | Accept this collection's remote sources over plain `http://`, or a WIS2 broker over `mqtt://`: what they send is neither encrypted nor authenticated on the way (#1613). Without it each such setting logs a WARN at every load, and in a future release is to be a load error. Loopback hosts (`localhost`, `127.0.0.0/8`, `::1`) need none; hosts on a private network do. |
| `expected_interval` | no | measured | `geotiff`, `querydata`, `bufr`, `satellite`, `netcdf` and `nowcast` only: how often the collection's data arrives, an ISO 8601 duration such as `"PT6H"`. `collection_expected_interval_seconds` reports it in place of the measured spacing, which a staleness alert compares the data age with (see [Alerting](#alerting)): for an irregular feed, or one that keeps a single timestep or run. Not for a feed that arrives late: the alert allows for its measured delivery delay, `collection_expected_delay_seconds`. The key on any other engine type is a load error. |

### Discovery: WIS2 topics and WCMP2 records

A collection can say what it is in the WMO WIS2 vocabulary (#1356), an
experiment for the OGC MetOcean Common profile:

```toml
[collections.discovery]
wis2_topic = "weather/prediction/forecast/medium-range/deterministic/global"
wcmp2_record = "urn:wmo:md:int-ecmwf:aifs:oper:forecast"
```

- `wis2_topic` is a topic of the [WIS2 Topic Hierarchy](https://github.com/wmo-im/wis2-topic-hierarchy)
  from its earth-system-discipline level down, at any depth (`weather`,
  `weather/prediction`, …), without the channel, centre or data-policy
  levels. It is validated against the vendored release 1.3.0: an unknown
  level is a load error naming the levels allowed there. Levels below an
  `experimental` level are free. Every collection description (shared root,
  `/edr`, Maps, Tiles, Features, and each `/collections` entry) then carries
  it as `themes`: one theme of the scheme
  `https://codes.wmo.int/wis/topic-hierarchy/earth-system-discipline`, one
  concept per topic, its `id` the topic path, its `url` the scheme plus `/`
  plus the path, and its `title` the hierarchy's description of the last
  level.
- A collection fed by a WIS2 subscription (`[cap.wis2]`, `[bufr.wis2]`,
  `[grib.wis2]`)
  needs no `wis2_topic`: each subscribed topic, without its
  `{cache|origin}/a/wis2/{centre-id}/data/{core|recommended}/` levels and cut
  at its first wildcard, gives a concept, down to the deepest level the
  hierarchy has. A configured `wis2_topic` replaces them.
- `wcmp2_record` (`urn:wmo:md:<centre-id>:<local-id>`) adds a link with
  `rel: describedby` and `type: application/geo+json` to the record in the
  WIS2 Global Discovery Catalogue, `<catalogue>/collections/wis2-discovery-metadata/items/<record>`.
  The catalogue is the top-level `[discovery] catalogue` of `config.toml`
  (default `https://wis2-gdc.weather.gc.ca`, http(s) only); a collection's
  own `[discovery]` cannot set it. A reload that changes only the catalogue
  rebuilds no engine.
- A WIS2-fed collection without `wcmp2_record` links the records its
  notifications name instead: each valid `properties.metadata_id`, sorted
  by id, at most 64 per collection. Only a record of the centre that
  published the notification counts: `<centre-id>` is the one in its topic. They are kept in memory: a reload keeps
  them, removing the collection drops them, and after a restart they return
  with the next notifications.
- `/collections?q=` and `query=` also match the topic: `/` separates words,
  so `q=weather/prediction` finds every collection classified below it. The
  HTML collection page and catalog rows show the topic as a chip that runs
  that search, and link the record.

### Per-File Collection Configs

Instead of defining all collections inline in `config.toml`, you can split them into individual `.toml` files in a directory:

```
/etc/meteocore/
├── config.toml
└── collections.d/
    ├── 01-radar-opera.toml
    ├── 02-radar-fmi.toml
    ├── 10-gfs-global.toml
    └── cities.toml.disabled     # not loaded (non-.toml extension)
```

Enable by setting `collections_dir` in `[server]`:

```toml
[server]
collections_dir = "collections.d"   # relative to config.toml, or absolute
```

Each file contains one collection using the same fields as `[[collections]]`, but without the wrapper:

```toml
# collections.d/01-radar-opera.toml
id = "radar-opera"
title = "OPERA Radar Composite"
description = "European radar reflectivity composite"
engine_type = "geotiff"
apis = ["edr", "wms", "maps", "tiles"]

[geotiff]
filename_template = "OPERA@%Y%m%dT%H%M@0@ACRR.tiff"
parameter = "reflectivity"
unit = "dBZ"

[wms]
colormap = "radar_dbz"

# Optional: bound the /preview SPA's time slider for collections whose
# archive is far wider than the useful scrubbing range (e.g. a STAC
# catalogue spanning years of 5-min mosaics). ISO 8601 positive duration.
# Only affects the preview manifest — the underlying engine is unchanged.
[preview]
time_window = "PT12H"
```

**Key behaviors:**
- **Coexists with inline collections.** Both `[[collections]]` in `config.toml` and files in `collections_dir` are loaded and merged. Inline collections load first, then directory files sorted alphabetically by filename.
- **Duplicate IDs are rejected.** If the same `id` appears in both inline config and a directory file (or in two directory files), startup fails with an error naming both sources.
- **Only `.toml` files are loaded.** Rename to `.toml.disabled` (or any non-`.toml` extension) to disable a collection without deleting the file.
- **`id` is required in file content**, not derived from the filename. A warning is logged if the filename stem differs from the `id`.
- **Missing directory is a hard error.** If `collections_dir` is set but the directory doesn't exist, the server refuses to start.
- **Hot-reload picks up changes.** `POST /admin/collections/reload` re-reads the directory, loading new files, removing deleted ones, and applying edits.
- **Filesystem watcher** (`watch_collections_dir = true`) triggers the same reload automatically on add/edit/remove — debounced, no manual reload needed. **Trust model:** the watcher is authorized by *filesystem write access to `collections_dir`*, not the HTTP `ADMIN_TOKEN` that gates `POST /admin/collections/reload`. Anyone who can write a collection file already controls what the server serves. When both are active, a startup WARN makes the asymmetry explicit. Keep `collections_dir` writable only by trusted principals (avoid shared/NFS mounts).

## Data Engines

Every engine that polls a directory or object prefix skips a publisher's
temporary files: hidden names (`.name`, written and then renamed into place)
always, and names ending in `.tmp` or `.part`. Where an engine also reads
subfolders, it skips every file inside a hidden folder below the configured
directory or prefix, such as the `.~tmp~/` that rsync `--delay-updates`
stages files in; a dot folder in the configured path itself is fine. A
partial file is therefore never parsed; the finished file is picked up
under its own name on the next poll. GeoTIFF leaves the suffixes to its
`exclude_patterns`.

### CSV

Fixed columns: `location, latitude, longitude, time` (in that order). All remaining columns become parameters. Parameter units are mapped in `engine-csv/src/loader.rs`.

```csv
location,latitude,longitude,time,temperature,humidity,wind_speed
Helsinki,60.1699,24.9384,2024-01-01T00:00:00Z,-2.5,85.0,3.2
```

`time` is RFC 3339 with a mandatory UTC offset (`Z`, `UTC`, `+02:00` or `+0200`; a space may replace the `T`) and is stored as UTC. A timestamp without an offset fails the load: it is never assumed to be UTC. A file whose rows carry more than one distinct offset, say `Z` and `+02:00`, still loads with every row converted correctly, but logs one WARN per load naming the file, the number of distinct offsets and the row count per offset — a mix usually means concatenated exports or local time across a DST switch. `Z`, `UTC` and `+00:00` count as one offset.

List `wms`, `maps` or `tiles` in `apis` to show the stations on a map: see [Station symbol layers](#station-symbol-layers).

### GeoJSON

Standard GeoJSON FeatureCollection files (RFC 7946). Requirements:

- **Coordinates must be in WGS84 (EPSG:4326).** The engine validates all coordinates fall within lon -180..180, lat -90..90 and rejects files in projected CRS with a helpful error message.
- **Supported geometry types:** Point, Polygon, MultiPolygon.
- **Feature IDs:** Extracted from the top-level `"id"` field on each GeoJSON feature object. Falls back to array index if absent.
- **Properties:** Mapped to `PropertyValue` enum (String, Integer, Float, Bool, Null). Nested objects/arrays are serialized to string.

**Security limits** (hardcoded in `engine-geojson/src/loader.rs`):

| Limit | Value | Purpose |
|-------|-------|---------|
| Max file size | 500 MB | Prevents memory exhaustion |
| Max features | 1,000,000 | Prevents excessive load time |
| Max coords per geometry | 100,000 | Prevents geometry bombs |

**Spatial indexing:** R-tree (`rstar` crate) built from per-feature bounding boxes, bulk-loaded at startup in O(n log n).

**Converting projected data to WGS84:**

```bash
ogr2ogr -f GeoJSON -t_srs EPSG:4326 output.geojson input.geojson
```

### GeoTIFF

Cloud-Optimized GeoTIFF (COG) files with tiled layout. Implements `EdrEngine` (EDR) for position/area queries returning CoverageJSON, and `MapEngine` (WMS/Maps/Tiles) for raster tile rendering.

**Requirements:**
- **Must be tiled.** Strip-based TIFFs are not supported. Convert with: `gdal_translate -co TILED=YES -co COMPRESS=DEFLATE input.tif output.tif`
- **One parameter per collection.** Each collection reads a single band from the GeoTIFF files. Multi-band files are supported — select the band with the `band` config field (1-based).
- **Files are discovered by filename pattern.** Each file must contain a parseable timestamp in its filename (e.g., `radar_20260325T1200Z.tif`).

#### Preparing COG Files

**Quick recipe (GDAL 3.1+):**

```bash
gdal_translate -of COG \
  -co COMPRESS=DEFLATE \
  -co PREDICTOR=YES \
  -co BLOCKSIZE=256 \
  -co OVERVIEW_RESAMPLING=AVERAGE \
  -co OVERVIEWS=AUTO \
  input.tif output_cog.tif
```

For radar/classification data, use nearest-neighbor resampling to preserve discrete values:

```bash
gdal_translate -of COG \
  -co COMPRESS=DEFLATE \
  -co PREDICTOR=YES \
  -co BLOCKSIZE=256 \
  -co OVERVIEW_RESAMPLING=NEAREST \
  -co OVERVIEWS=AUTO \
  -a_nodata 255 \
  radar_input.tif radar_cog.tif
```

**Recommended settings:**

| Setting | Value | Rationale |
|---------|-------|-----------|
| Tile size | 256x256 | Matches Tiles API tile size. Smaller tiles = more granular caching. |
| Compression | Deflate | Best ratio with predictor. Tile cache stores compressed bytes. |
| Predictor | 2 (integer) or 3 (float) | Use `PREDICTOR=YES` with COG driver for automatic selection. |
| Overviews | Powers of 2, auto | Without overviews, every low-zoom tile reads full-resolution data. |
| Overview resampling | NEAREST for discrete data, AVERAGE for continuous | Radar: NEAREST preserves categories. Temperature: AVERAGE avoids aliasing. |

**Settings to avoid:**

| Setting | Problem |
|---------|---------|
| Strip layout (no tiling) | Server rejects with "Not a tiled TIFF" error |
| Tile size > 512x512 | Wastes bandwidth/memory on partial reads |
| JPEG compression | Not supported by the server's TIFF reader |
| No overviews | Every low-zoom request reads full resolution — very slow for large files |

#### Supported CRS

Queries are always in WGS84 (lon/lat). The engine reprojects internally when the source files use a projected CRS.

| CRS | GeoKey Code | Example |
|-----|-------------|---------|
| WGS84 / CRS84 | Geographic (model type 2) | EPSG:4326 |
| Transverse Mercator | ProjCoordTrans = 1 | EPSG:3067 (TM35FIN) |
| Lambert Azimuthal Equal Area | ProjCoordTrans = 10 | EPSG:3035 (ETRS89-LAEA) |
| Lambert Conformal Conic (2SP) | ProjCoordTrans = 8 | Various national grids |
| Stereographic | ProjCoordTrans = 14 | FMI/DMI ODIM radar composites |

CRS parameters are read from GeoTIFF GeoKeys (tag 34735). Files without GeoKeys are assumed WGS84. Rotated or skewed rasters are not supported.

When reprojecting, `bbox_to_pixels()` samples 20 points along each bbox edge (not just 4 corners) to capture projection curvature — critical for TM at high latitudes.

#### Supported Compression & Data Types

| Compression | Notes |
|-------------|-------|
| None | Uncompressed tiles |
| Deflate | zlib/deflate (TIFF compression tag 8 or 32946) |
| LZW | TIFF-specific LZW with early code size switch |

| Data Type | Bits | Notes |
|-----------|------|-------|
| UInt8 | 8 | Common for radar/classification data |
| UInt16 | 16 | Common for satellite imagery |
| Int16 | 16 | Signed, e.g., temperature offsets |
| Float32 | 32 | Standard for continuous fields |
| Float64 | 64 | High-precision fields |

Values are converted to `f64` internally. Physical values: `physical = raw * scale + offset`.

#### Data Source Modes

| Mode | Config | Description |
|------|--------|-------------|
| Local directory | `data_path = "path/to/dir"` | Scans a local directory |
| Fixed remote prefix | `data_path = "s3://bucket/prefix/"` | Scans a single S3/HTTP prefix |
| Dynamic remote prefix | `endpoint` + `bucket` + `prefix_pattern` | Expands date-based prefixes on each poll cycle (one per day, or per hour when the template has `%H`) and lists them concurrently, at most eight at a time |
| STAC catalog | `stac_url` + `stac_asset_allowlist` | Discovers files via STAC API items endpoint |

#### Polling and File Discovery

The engine polls for new files at a configurable interval (`poll_interval_secs`, default 30s):

- **Local files:** A new file is held in a "pending" state until two more poll cycles see the same size, to confirm it is fully written (size stability check).
- **Excluded files:** Local files and remote objects whose names match `exclude_patterns` (default: `*.tmp`, `*.part`) are skipped before the filename is matched, so a partial upload never replaces the finished file of the same timestamp or counts toward `max_files`. Hidden files (`.name`) are skipped whatever `exclude_patterns` holds, and so are remote objects in a hidden folder below the prefix.
- **Remote files:** Uses COG byte-range reads to fetch only the first 512 KB, which hold a COG's IFD header, for metadata. Falls back to a full download only when those bytes do not parse as a COG. When the range read itself fails, for example on a storage timeout, the file is skipped for that poll cycle and its header is read again on the next one.
- **Remote files that change after the scan:** a tile range the store refuses for good is not retried. A 404, a 416, or a response showing the object is now shorter than the range means the object is gone: that request draws the tile as nodata (nulls in EDR), and the timestep leaves the catalog at once, so later requests resolve to a timestep that exists. While the listing still names the same object, by key or STAC asset URL and size, it stays out; a new object at that timestep is catalogued again. A 401 or 403 is about the server's credentials, not the data: it answers 503 without retries, so no cache keeps a gap. The timestep stays, and a WARN is logged at most once a minute per collection. Other failed tile reads are retried twice, then answer 503.
- **Metadata caching:** Files with unchanged size reuse their cached metadata across poll cycles.
- **Failure handling:** If a poll cycle fails, or finds no file where the old catalog had some, the old catalog is preserved. A poll whose LIST or header reads failed backs the next one off, doubling the wait each time up to 16× `poll_interval_secs`. A listing that finds no file is no failure: the next poll comes at the interval, so files a late source publishes are picked up at once.
- **Duplicate timestamps:** Lexicographically last filename wins.

#### STAC Catalog Integration

The engine can discover GeoTIFF files via a STAC API instead of directory listing. Useful when the data provider exposes a STAC catalog but denies S3 LIST operations (e.g., MET Norway radar).

**How it works:**
1. On startup, fetches collection extent from the STAC collection endpoint (bbox + temporal interval)
2. Right after, in the background, the first poll lists the last hour of items and loads the newest ones' headers; nothing waits on it
3. When a query arrives for a window the catalog does not hold, fetches STAC items for that datetime range on-demand. A listing longer than the request's deadline is continued by the next query over the same window, and a window older than everything a full `max_files` catalog keeps is not listed
4. Creates lightweight stubs from STAC metadata (datetime, bbox, asset URL)
5. GeoTIFF headers the poll did not load are loaded lazily via COG byte-range reads when pixel data is first needed
6. Loaded metadata is cached — subsequent queries skip all HTTP
7. Later polls only fetch newly published items (incremental)

**Security:**
- `stac_url` is operator configuration: it is trusted and fetched as written, an internal or loopback address included. The rules below cover what the STAC server answers, since its asset and `next` links are not the operator's.
- `stac_asset_allowlist` is mandatory (SSRF protection). Every asset URL must match at least one prefix, and each prefix's path must end in `/`, so that `https://host/data` cannot also admit `https://host/data-staging/`; an entry without the `/` is a load error.
- A plain `http://` `stac_url` or allowlist entry loads with a WARN naming it, unless the collection sets `allow_insecure_http = true`.
- HTTP redirects disabled (prevents redirect-based SSRF).
- Pagination `next` links must be same-origin as the items URL.
- Only `http://` and `https://` asset URLs are accepted.

**Config example:**
```toml
[[collections]]
id = "radar-no-composite-dbzh-stac-cog"
title = "MET Norway — radar reflectivity mosaic (STAC, COG)"
engine_type = "geotiff"
apis = ["edr", "wms"]

[collections.geotiff]
stac_url = "https://radar-stacapi.met.no/v1/collections/Mosaic-Norway-v1/items"
stac_asset_key = "data"
stac_asset_allowlist = ["https://rgw.met.no/"]
parameter = "reflectivity"
unit = "dBZ"
nodata = 255
max_files = 24
poll_interval_secs = 60

[collections.wms]
colormap = "radar_dbz"
```

#### Tile Caching

The engine caches **compressed** tile bytes of remote sources (not decoded pixels) in a lock-free LRU cache (~58x better memory efficiency than caching decoded tiles). Default cache size is 256 MB (`tile_cache_mb`). Set to 0 to disable. A local collection reads its files through the page cache and builds no tile cache. [`/admin/cache-plan`](#memory-and-caches) reports what a remote collection's frames need, every frame in the window at their mean encoded size, and suggests a size.

#### Security Limits

| Limit | Value | Constant | Purpose |
|-------|-------|----------|---------|
| Max raster dimension | 100,000 px | `MAX_RASTER_DIMENSION` | Prevents loading enormous files |
| Max decoded tile size | 64 MB | `MAX_DECODED_TILE_BYTES` | Prevents decompression bombs |
| Max area query pixels | 1,000,000 | `MAX_AREA_PIXELS` | Prevents huge area queries |
| Max remote file size | 50 MB | `MAX_REMOTE_FILE_SIZE` | Prevents downloading oversized files |
| Max filename length | 255 chars | `MAX_FILENAME_LENGTH` | Prevents abuse via long filenames |

#### GeoTIFF Config Fields

| Field | Required | Default | Description |
|-------|----------|---------|-------------|
| `filename_template` | * | — | Strftime-based template, e.g., `"radar_%Y%m%dT%H%MZ.tif"`. Auto-derives regex and timestamp format. The whole filename must match, so partial uploads such as `….tif.tmp` never do. |
| `filename_pattern` | * | — | Explicit regex with `(?P<timestamp>...)` capture group. Requires `timestamp_format`. Used as written: anchor it with `^…$`, or partial uploads may match (a WARN at load says so). |
| `timestamp_format` | * | — | chrono strftime format for the captured timestamp |
| `parameter` | yes | — | Parameter name, e.g., `"reflectivity"` |
| `unit` | yes | — | Unit of measurement, e.g., `"dBZ"` |
| `poll_interval_secs` | no | `30` | Directory poll interval in seconds. Must be > 0. |
| `tile_cache_mb` | no | `256` | Remote tile cache size in MB. Set to 0 to disable. A local `data_path` builds none. A reload that changes only this key keeps the collection's engine and resizes its cache in place, unless it turns the cache on, or a new cache at that size would have fewer shards or over four times as many: then the collection is rebuilt with an empty cache. A number pins it; `{ min = …, max = … }` leaves it to the [memory plan](#cache-and-budget-sizes-memorycaches) within those bounds. |
| `band` | no | `1` | Band number to read (1-based). A file without that band is skipped with a warning, and the collection fails to load when no file has it. A STAC asset without it reads as nodata, with a warning when its header is read. |
| `max_files` | no | none | Keep only the N most recent files by timestamp. |
| `nodata` | no | from file | Override nodata value. |
| `scale` | no | from file | Override scale factor. `physical = raw * scale + offset` |
| `offset` | no | from file | Override offset. |
| `exclude_patterns` | no | `["*.tmp", "*.part"]` | Glob patterns for files to skip. |
| `endpoint` | no | — | S3-compatible endpoint URL |
| `bucket` | no | — | S3 bucket name. Required when `endpoint` is set. |
| `prefix_pattern` | no | `""` | Object prefix, optionally with strftime date templates. An hour specifier (`%H`, e.g. `"ABI-L2-CMIPF/%Y/%j/%H/"`) lists one prefix per hour and requires a `time_window` of at most 24 h (use a day-level template for longer windows); minutes, seconds and unknown specifiers are rejected at load. |
| `time_window` | no | none | ISO 8601 duration for file selection, e.g., `"-PT2H"` |
| `scan_days` | no | auto | Number of days to scan for date-based prefixes |
| `stac_url` | no | — | STAC API items endpoint URL |
| `stac_asset_key` | no | `"data"` | Which STAC asset key to use |
| `stac_asset_allowlist` | no | — | Required SSRF protection when `stac_url` is set; each entry's path ends in `/` |

\* Either `filename_template` **or** both `filename_pattern` + `timestamp_format` must be set (not required in STAC mode).

#### Troubleshooting

| Error | Cause | Fix |
|-------|-------|-----|
| "Not a tiled TIFF (TileWidth missing)" | Strip layout | `gdal_translate -co TILED=YES -co COMPRESS=DEFLATE input.tif output.tif` |
| "Raster dimensions exceed maximum" | File > 100,000 x 100,000 px | Downsample or use overviews |
| "No matching GeoTIFF files found" | Pattern mismatch | Check `filename_template` against actual filenames |
| "Either data_path, endpoint+bucket, or stac_url must be configured" | Missing data source | Set one of the three data source modes |
| "band = 2, but … has 1 band(s)" | `band` names a band the file does not have | Check the band count with `gdalinfo`; set `band` |
| Empty results / all-None values | Wrong band or missing nodata | Check the bands with `gdalinfo`; set `nodata` |
| Slow poll cycles | Many remote files or non-COG layout | Set `max_files` and/or `time_window`; convert to COG |

### GRIB2

GRIB2 files from NWP models. The engine discovers data via index sidecar files, fetches individual GRIB messages via byte-range reads. Primary targets: ECMWF IFS open data on S3 (JSON-lines index) and NOAA GFS (wgrib2 index).

**Requirements:**
- **Index sidecar files** — either ECMWF JSON-lines (default, `_offset`/`_length` per message) or wgrib2 colon-separated text (set `index_format = "wgrib2"`).
- **Regular lat/lon grid** — Template 3.0 (equidistant cylindrical).
  Row/column-major, reversed and alternating scans are normalized; staggered
  scan flags are rejected. The unstructured grids of ICON (template 3.101)
  are interpolated onto one, for [files found by name](crates/engine-grib/README.md#files-found-by-name).
- **Data source:** S3/HTTP remote (default) or a local directory (`data_path`).

**Data access pattern:**
1. Poll S3 prefix (or local directory) for index files (lightweight, ~35 KB each); download new sidecars in batches of up to eight concurrent reads, the newest run's first and each run's in step order, within the bucket's request limit, which starts at 16 and is cut by its `503 SlowDown`s. Once a read of a batch fails while the bucket backs off, the poll reads no more indexes: the collection keeps what it has and the next poll reads the rest (#1530)
2. Parse index → build catalog: `(reference_time, step) → (file_url, message_offsets)`
3. On query: byte-range read for the specific GRIB message (~500 KB per surface field)
4. Decode message → regular lat/lon grid → serve via EdrEngine/MapEngine

**Multi-parameter collections:** Unlike GeoTIFF (one band per collection), a GRIB collection exposes all parameters from the data source. EDR queries select parameters via `parameter-name`. MapEngine uses per-parameter WMS layers.

Set `level_types` to create separate collections from one source:

```toml
[collections.grib]
data_path = "path/to/grib-and-index-files"
level_types = ["single", "pressure", "model"]
```

For a configured ID `forecast`, this registers only the enabled families present
in the indexed data (after the `parameters` filter):

| Collection | Fields | Vertical axis |
|---|---|---|
| `forecast-single` | Surface, fixed-height and named surface/layer products, including 2 m temperature, 10 m wind and precipitation | None |
| `forecast-pressure` | Isobaric fields (`pl`) | Pressure in hPa |
| `forecast-model` | Model/hybrid fields (`ml`) | Model level number, dimensionless |

All three share one scan/poll loop, storage client and decoded-grid cache; the
`grid_cache_mb` budget applies to the source. Separate files for the same run
and forecast step are combined. Newly discovered families are registered by the
background registration check (normally within 30 seconds after a successful
poll), using the accepted configuration. The base ID is a source, not a fourth
collection. Derived IDs must not collide with configured collection IDs.

Decoded grids retain the decoder's `f32` values in the shared cache: a
1440×721 field uses about 4 MiB for values. Interpolation, coordinates and unit
conversion use `f64`; this storage choice does not reduce decoder precision.

Parameter discovery reads GRIB headers without unpacking whole fields or filling
the grid cache. It probes up to 32 missing parameters per scan, eight at a time;
normal headers need one 4 KiB range. Larger headers use additional bounded reads.
Full fields are fetched and decoded when queried.

Pressure/model EDR queries accept `z` as one level, a list, or an interval.
A single level produces a `PointSeries`; multiple levels produce one
`VerticalProfile` per timestep. Area/radius queries include a `z` axis and default
to all levels. Maps/Tiles select one level with `elevation` (WMS: `ELEVATION`), defaulting to
the largest available pressure/model level in the selected run. Levels are
selected exactly; unavailable levels are errors. Missing parameter/level pairs
are null in EDR; Maps requires the requested field to exist. Model levels are
ordinal coordinates, not converted to altitude or pressure.

Omitting `level_types` preserves the existing collection ID and canonical-level
view without a vertical axis. The single-level view also selects a canonical
fixed level per short name when names repeat, preferring near-surface products;
its labels retain qualifiers such as “2 m above ground”. Pressure/model parameter
labels describe the field without fixing it to one level. Soil-depth and
isentropic or isothermal fields are outside these three families; index levels must be
non-negative integers (e.g. fractional pressure levels are not supported).

Wgrib2 named surfaces retain distinct identities: ground, mean sea level,
whole atmosphere, tropopause, top of atmosphere, cloud bases, tops and layers,
cloud ceiling and other named levels are not
aliases. Canonical selection prefers ground/MSL/whole-atmosphere products over
named upper-air products, while retaining the usual 2 m/10 m defaults. Soil
layers retain both depth boundaries internally, even in the legacy view.
Genuine repeated keys produce one warning summary per scan after parameter
and level-family filtering, with per-record details at DEBUG; the index alone
cannot establish whether the payloads match.

A runnable example using the committed pressure-level fixture is
[`testdata/grib-local/split-levels.toml`](testdata/grib-local/split-levels.toml).

Requested times use the newest run whose published valid-time extent contains
the request, snapping to the nearest step within that extent. A pinned run never
falls back to another run.

Position queries fetch/decode each field once for all requested coordinates,
including `MULTIPOINT`, with at most four field jobs in flight per query. Reads
share the 30-second EDR deadline. Repeating a query at another coordinate reuses
decoded fields that still fit in the source's shared cache; a long forecast
window can exceed that cache and require reads again. After compact decoding,
120 global 0.25° fields still occupy about 475 MiB, exceeding the default
`grid_cache_mb = 256` even for one parameter at one level.
[`/admin/cache-plan`](#memory-and-caches) reports each source's demand on its
grid and message caches, 16 fields of its grid and 16 of its messages, and
suggests sizes: about 0.44 GiB of grid cache for a 0.1° global grid.

For repeated forecast queries at different coordinates, an optional cache keeps
the smaller, compressed GRIB messages after decoded grids are evicted. Enable
it in the source's existing `[collections.grib]` section, for example:

```toml
message_cache_mb = 128
```

This budget is **additional to** `grid_cache_mb` and defaults to `0` (disabled).
Both caches are shared by the source's single/pressure/model collections and
EDR/Maps/WMS/Tiles requests. A decoded-grid miss can reuse a retained message
without a GET (or tail-record HEAD), but still pays the decode cost. Memory is
bounded by message bytes plus cache overhead; compressed sizes vary by field,
so a working set larger than this budget can still require downloads.
`grib_message_cache_hits_total`, `grib_message_cache_misses_total`,
`grib_message_cache_bytes`, and `grib_message_cache_capacity_bytes` report the
cache per source collection. Header discovery does not fill this cache.

Position queries on CCSDS-packed fields (template 5.42, as ECMWF IFS and AIFS
publish them) decode only the blocks of a field their points need. The first
read of a message decodes its payload, without building a grid, and keeps a
small index of where each block of 4096 values starts: about 1.2 KB for a
0.25° global message, 6.5 KB at 0.1°. A message the compressed-message cache
keeps is decoded only through the last block the query's points need, and a
later point further on extends the index from the cached bytes, with no GET
(#1337); the pre-warm, and a message read for one field alone, index all of
it. Later point queries on that message decode just the blocks holding each
point's four neighbours, from the compressed-message cache or one GET. Values
are bit for bit those of the full decode. `point_index_cache_mb` bounds the
indexes per source; `0` turns this path off. Complex packing with spatial
differencing (template 5.3, all of GFS 0.25°) reads alike by grid rows, from
an index of 100–140 KB per message (#1302); fields with a bitmap read a
prefix holding it. Unset, `point_index_cache_mb` is 25 % of
`message_cache_mb`, never below 16 MiB, so the indexes of the GFS messages
the message cache keeps stay resident with them (#1333); without a message
cache it is 16. Other packings, CCSDS fields
with a bitmap, and fields the decoded-grid cache would keep while no message
cache is set are decoded in full as before. `grib_point_index_cache_*` report
the index cache, and `grib_point_fields_total{path="partial"|"full"}` counts
position fields by how they were read.

Without a compressed-message cache, or when a query's messages would not all
fit in it, such a query also fetches only the bytes it needs. A message
already indexed costs one range GET of the blocks holding the points, a few
kilobytes. One not yet indexed costs one GET of a prefix, from the message
start to past the last block the points need, predicted from an indexed
message of the same parameter, and at most one more GET when the prediction
falls short. Northern points need little of a message, about 15 % at 60°N;
southern ones most of it, about 80 % at 34°S. The first messages a source
reads are fetched whole: nothing is indexed yet to predict from. A message
cache that holds a query's messages keeps them whole as before, so later
queries and maps read them from memory. `grib_point_fetches_total` and
`grib_point_fetch_bytes_total` count these GETs and their bytes by `mode`:
`whole`, `prefix`, `range` or `continuation`.

With a message cache, the first position query of a new run need not wait on
storage either (#1335). Position queries note, per source, the parameters
and levels they read, a derived wind speed its u and v components. When a
poll catalogues new steps of the newest run, the source fetches those steps'
messages of everything read in the last 24 hours into the message cache and
indexes them as a first query would, so that query answers from memory. Each
run takes at most a quarter of `message_cache_mb`, the earliest steps first,
two GETs at a time on the poll runtime, and nothing of a parameter level
whose messages of the run the cache cannot hold (a query over it then
fetches only parts of them). A source nobody queried makes no such request. Area,
radius, cube and trajectory queries and map tiles do not count as reads;
WMS GetFeatureInfo, answered by a position query, does.
What was read lives in memory: after a restart nothing is pre-warmed until
clients read again. While the source backs off, an S3 bucket after a
`503 SlowDown` or an HTTP host after a 429, a poll fetches nothing and one
under way stops before its next GET; what is left is fetched by the first
poll after the back-off has cleared, while the run is the newest (#1530).
The map read-ahead below makes no GET then either.
`grib_prewarm_gets_total` and `grib_prewarm_bytes_total`
count its storage reads per source, `grib_prewarm_hits_total` the pre-warmed
messages a request then read. `prewarm = false` turns it off.

Map animations read ahead the same way (#1335). When a WMS, Maps or Tiles
view (a tile or an image) draws a step of a parameter less than a minute
after it drew the step before, the source fetches the messages it would
draw at that run's next `read_ahead` steps (default 3) carrying the
parameter into the message cache, on the GRIB I/O runtime, so a client
stepping forward through a cold run waits on storage for its first two
frames only. A view that draws one step, however often, reads nothing
ahead. A frame plans once in five minutes, whatever its tiles; nothing is
fetched that the message or grid cache holds, and nothing backwards or past
the run's last step. What it has queued, in flight and fetched but not yet
read stays within half the cache's cold ring (about 14–16 MB up to 1 GiB,
a quarter of `message_cache_mb` at most), nearest steps first; a frame read or
evicted gives its room back, and one nobody reads after two minutes stops
holding it. The two GETs in flight are shared with the
pre-warm. A fill is admitted undecoded and read once without promotion, as
a map's own fill is, so an animation evicts nothing the hot ring keeps; a
fill that does not decode is evicted when read. A request for a message the
read-ahead is fetching joins that GET, for at most half its remaining time,
then reads the message itself. `grib_read_ahead_gets_total`,
`grib_read_ahead_bytes_total` and `grib_read_ahead_hits_total` count it per
source; `read_ahead = 0` turns it off.

Area and radius queries also load up to four parameter/level fields concurrently.
The first field determines the grid and supplies its own output values; it is
not fetched twice when the cache is disabled. The combined output and polygon
mask budgets are checked before loading the remaining fields. These jobs share
the EDR deadline and preserve requested level order, missing-field nulls and
polygon masking.

**Automatic unit conversion** (config-free):

Unit conversion is driven by the WMO `(discipline, category, parameter_number)` triple read from each GRIB message, not by short-name tables. Source units come from WMO Code Table 4.2 plus per-center overlays for local parameter numbers 192–254.

| Source Unit | Display Unit | Conversion |
|-------------|-------------|------------|
| K | °C | −273.15 |
| K (temperature difference, e.g. dewpoint depression) | K | identity |
| Pa | hPa | ×0.01 |
| kg m⁻² | mm | ×1 (accumulated liquid-equivalent, WMO standard triples) |
| kg m⁻² s⁻¹ | mm/h | ×3600 (precipitation rate, e.g. PRATE, ECMWF `tprate`) |
| m (metres of water) | mm | ×1000 (ECMWF local params 193/198/254) |
| proportion (0–1) | % | ×100 |

Geopotential (`z`, m² s⁻²) is served as stored: divided by g₀ it is geopotential height, another quantity, which the collection gets as a [derived parameter](#derived-geopotential-height) where it has none.

Adding a new provider only requires new center-overlay entries if it uses local parameter numbers 192–254. Providers that use standard WMO triples (ECMWF IFS, NOAA GFS) are handled automatically.

**Supported compression:**

| Method | Notes |
|--------|-------|
| Simple packing (5.0) | Pure Rust |
| Complex packing (5.2, 5.3) | Pure Rust |
| CCSDS/AEC (5.42) | Requires `libaec-sys` (C dep). Used by ECMWF. |

#### GRIB Config Fields

Exactly one of `data_path`, `endpoint`+`bucket` and `[grib.azure]` must be set.

| Field | Required | Default | Description |
|-------|----------|---------|-------------|
| `data_path` | * | — | Local directory of `.grib2` + index files, or an `s3://`/`http(s)://` fixed-prefix URL. |
| `endpoint` | * | — | S3-compatible endpoint URL. |
| `bucket` | * | — | S3 bucket name. |
| `[grib.azure]` | * | — | Azure Blob container read with a SAS token its `token_url` issues: `account`, `container`, `token_url` and optionally `endpoint`. See the [engine-grib README](crates/engine-grib/README.md#configuration). |
| `[grib.fallback]` | no | — | Second remote source of the same files, `endpoint`+`bucket` or `[grib.fallback.azure]`, read while the first throttles or cannot be reached. |
| `prefix_pattern` | * | — | Object prefix with optional strftime date templates (e.g. `"%Y%m%d/{run}z/ifs/0p25/oper/"`); the run hour goes in `{run}`, not `%H`, and each of `run_hours` is substituted there as two digits. Today's and yesterday's runs are listed, newest first. Unknown specifiers, and `{` or `}` other than `{run}`, are rejected at load. Required for S3 and Azure; optional literal sub-prefix for `data_path`. |
| `index_format` | no | `"ecmwf-json"` | Index format: `"ecmwf-json"` (JSON-lines, ECMWF open data) or `"wgrib2"` (colon-separated text, NOAA GFS). |
| `index_suffix` | no | `".index"` | Suffix for index sidecar files |
| `data_suffix` | no | `".grib2"` | Suffix for GRIB data files |
| `poll_interval_secs` | no | `300` | Poll interval in seconds |
| `max_runs` | no | none | Keep only the N most recent forecast runs |
| `expected_steps` | no | none | The steps the producer publishes, by run hour: `{ "00" = "0/144/3,150/360/6", "06" = "0/144/3" }`. The run the newest one replaces is then evicted as soon as every listed step has been read, not after 30 minutes without a new index file. Needs `max_runs`. See the [engine-grib README](crates/engine-grib/README.md#configuration). |
| `time_window` | no | none | ISO 8601 duration for valid time filtering |
| `level_types` | no | omitted | Optional non-empty list of `"single"`, `"pressure"`, `"model"`; creates separate collections for enabled families present in the data. |
| `parameters` | no | all | Optional parameter filter, e.g., `["2t", "msl", "tp"]`. Strongly recommended with `index_format = "wgrib2"` (a single GFS file can have ~700 messages). |
| `grid_cache_mb` | no | `256` | LRU cache size for decoded grids. A reload that changes only this key, `message_cache_mb` or `point_index_cache_mb` keeps the collection's engine and resizes its caches in place, keeping what fits; turning a cache on or off, or a size whose cold ring would no longer hold a 0.1° field, rebuilds the collection with empty caches. A number pins it; `{ min = …, max = … }` leaves it to the [memory plan](#cache-and-budget-sizes-memorycaches) within those bounds. |
| `message_cache_mb` | no | `0` | Optional compressed GRIB message cache in MiB; additional to `grid_cache_mb`, shared by the source's level collections. `0` disables it. A number pins it; `{ min = …, max = … }` leaves it to the [memory plan](#cache-and-budget-sizes-memorycaches) within those bounds. |
| `point_index_cache_mb` | no | 25 % of `message_cache_mb`, at least `16` | Point-index cache in MiB, per source, one shard: position queries on CCSDS (5.42) and complex-packed (5.3) fields decode only the blocks or rows their points need. An index is 1–6 KB for CCSDS and 100–140 KB for GFS 0.25°: 13–20 % of a temperature message, up to 23 % of a precipitation one. Unset, it is 25 % of `message_cache_mb`, room for the index of every GFS message that cache keeps: 256 MiB for `1024`; 16 MiB without a message cache. A CCSDS source fills only a small part of it. A value set, `0` included, is the size. `0` disables that path. A number pins it; `{ min = …, max = … }` leaves it to the [memory plan](#cache-and-budget-sizes-memorycaches) within those bounds. |
| `prewarm` | no | `true` | As the poll catalogues new steps of the newest run, fetch their messages of the parameters and levels EDR position queries read in the last 24 hours into the message cache, and index them, so the first query of the new run reads nothing from storage. At most 25 % of `message_cache_mb` per run, earliest steps first, two GETs at a time; nothing without a message cache or a recent read, and nothing of a parameter level whose messages of the run the cache cannot hold. What was read is kept in memory only: after a restart nothing is pre-warmed until clients read again. `false` turns it off. |
| `read_ahead` | no | `3` | Steps a map animation reads ahead: when a WMS, Maps or Tiles view draws a step within a minute of the step before, fetch the messages it would draw at that run's next `read_ahead` steps into the message cache, in the background. What is queued, in flight and unread stays within half the cache's cold ring and a quarter of `message_cache_mb`; two GETs at a time together with the pre-warm; nothing without a message cache, nothing the message or grid cache holds. At most `12`; `0` turns it off. |
| `run_hours` | no | `[0, 6, 12, 18]` | Model run hours to poll, 0–23, substituted into `{run}`. Must not be empty when `prefix_pattern` uses `{run}`; unused without it. |

#### GRIB Config Example

```toml
[[collections]]
id = "ecmwf-ifs"
title = "ECMWF IFS Global Forecast"
description = "IFS deterministic forecast (0.25 deg) from ECMWF open data"
engine_type = "grib"
apis = ["edr", "wms", "maps", "tiles"]

[collections.grib]
endpoint = "https://s3.eu-central-1.amazonaws.com"
bucket = "ecmwf-forecasts"
prefix_pattern = "%Y%m%d/00z/ifs/0p25/oper/"
poll_interval_secs = 300
max_runs = 2
parameters = ["2t", "msl", "tp", "tcc"]

[collections.wms]
colormap = "temperature"

[[collections.wms.parameters]]
name = "2t"
colormap = "temperature"

[[collections.wms.parameters]]
name = "msl"
colormap = "viridis"
min = 950.0
max = 1050.0
```

### ODIM Radar (HDF5)

Native weather-radar data in the ODIM_H5 format, read with a pure-Rust HDF5 parser (no `libhdf5` dependency). Two engine types share the reader:

#### `odim` — 2-D composites

One pre-projected reflectivity composite per timestep (FMI / DMI / SMHI / OPERA). Single parameter per collection. Source is a local directory or S3 (`endpoint` + `bucket` + `prefix_pattern`). Implements `EdrEngine` (position, area) and `MapEngine` (WMS / Maps / Tiles).

```toml
[[collections]]
id = "radar-opera"
title = "OPERA Radar Composite"
description = "European radar reflectivity composite"
engine_type = "odim"
apis = ["edr", "wms", "maps", "tiles"]
data_path = "testdata/radar-opera"     # local directory (a top-level CollectionConfig field)

[collections.odim]
filename_template = "OPERA@%Y%m%dT%H%M@0@ACRR.h5"
parameter = "reflectivity"             # required for COMP collections
unit = "dBZ"                           # required for COMP collections
# ...or stream from S3 instead of data_path (set inside [collections.odim]):
# endpoint = "https://s3.example.com"
# bucket = "radar"
# prefix_pattern = "%Y/%m/%d/"
poll_interval_secs = 300

[collections.wms]
colormap = "radar_dbz"
```

#### `odim-volume` — native polar volumes (PVOL), one collection per radar site

A single `odim-volume` source scans a directory / S3 prefix of `.h5` **polar volumes** spanning a whole radar *network*, then **auto-expands into one OGC collection per radar site** (ODIM `nod`), with id `{base_id}-{nod}` (e.g. `radar-fi-volume-fivih`). There is no network-level aggregate collection — each radar is its own collection.

- **Parameters are the bare ODIM quantities** — `DBZH`, `TH`, `VRADH`, `ZDR`, `RHOHV`, `KDP`, … The site *is* the collection (its single EDR location, its spatial/vertical extent), so the `nod` is not part of the parameter name.
- **Per-quantity WMS colormaps** via `[[wms.parameters]]` (with the bare quantity as `name`) on the source config — every per-site collection inherits them, so reflectivity, velocity, and dual-pol moments each get a fitting palette instead of one stretched over all of them.
- **Vertical dimension = elevation angle.** EDR `z` (and WMS `ELEVATION`) selects the sweep.
- **EDR** supports `position`, `locations` (the radar site), `area`, and **`trajectory`** — vertical cross-sections (RHI-like `Section` coverages, with `z` = height above the antenna via the 4/3-Earth beam model). `MapEngine` renders each quantity to WMS / Maps / Tiles.
- A radar site that appears in the source after the load, local or remote, becomes a new collection within about 30 s of the poll that finds it, with no reload, also when the source held no sites at load. A site whose volumes leave the source keeps its collection until the next `POST /admin/collections/reload`, or with `[odim] forget_sites_after` until it has been absent that long while other radars deliver, and `/health` lists it `degraded` ("site no longer present in the latest scan"), as a reload lists a site it drops. Until its volumes return it has no data: WMS lists it as one layer with the default style and no quantity layers or time dimension, and its maps are empty. WMS GetMap of the site or of any of its quantity layers, Maps maps and Tiles map tiles answer with the empty image of a view without data (`x-cache: EMPTY`; transparent in Maps and Tiles, and in WMS with `TRANSPARENT=TRUE`), at a time or without one, with `Cache-Control: public, max-age=60, must-revalidate`, never `immutable`. Nothing caches that image under a time, so a volume that comes back at a time asked for meanwhile, as a backfill does, is drawn. EDR answers 404 for its data. It is `ready` again, with its quantity layers, as soon as a poll finds its volumes.

```toml
[[collections]]
id = "radar-fi-volume"
title = "FMI radar polar volumes"
description = "Finnish radar polar volumes (ODIM_H5 PVOL) — one collection per site"
engine_type = "odim-volume"
apis = ["edr", "wms", "maps", "tiles"]
data_path = "testdata/radar-fmi-pvol"     # or S3: endpoint + bucket + prefix_pattern

[collections.odim]
poll_interval_secs = 300

[collections.wms]
colormap = "radar_dbz"          # fallback for any unlisted quantity

# Per-quantity palettes (name = bare quantity); inherited by every site.
[[collections.wms.parameters]]
name = "DBZH"
colormap = "radar_dbz"

[[collections.wms.parameters]]
name = "VRADH"                   # Doppler velocity — diverging palette
min = -48.0
max = 48.0
# color_stops = [...]            # blue → white → red about zero

[[collections.wms.parameters]]
name = "RHOHV"                   # correlation coefficient 0..1
colormap = "viridis"
min = 0.0
max = 1.0
```

A bare `LAYERS=radar-fi-volume-fivih` WMS request (or a Maps/Tiles request with no `parameter-name`) renders the site's primary quantity; use `LAYERS=radar-fi-volume-fivih/DBZH` to pick a specific moment. The layer is the full per-site collection id (`{base_id}-{nod}`) — replace `radar-fi-volume` with your source `id` and `fivih` with the radar's ODIM `nod`.

### QueryData

FMI QueryData (.sqd) binary format for NWP gridded data. Implements `EdrEngine` (EDR position queries) and `MapEngine` (WMS/Maps/Tiles rendering).

**Key characteristics:**
- **Binary format** with text header. Magic bytes: `@$°£Q`. Version 6.0+ only, little-endian.
- **Memory-mapped** file access via `memmap2` for zero-copy reads.
- **Multi-parameter:** Exposes all parameters from the file. `wms_parameter` config selects which to render for WMS/Maps/Tiles.
- **Polls directory** for latest `.sqd` file, atomically swaps via `ArcSwap`. Hidden (`.name.sqd`) and `.tmp` / `.part` files are never loaded.
- **EDR position queries** use bilinear interpolation across grid points.
- **Map rendering** uses nearest-neighbor resampling.
- **Missing value sentinel:** 32700.0 (treated as `None`).
- **Names:** a descriptor that ends in a short name in parentheses,
  `2 Metre Temperature (2t)`, goes by that short name on the map APIs: the
  WMS layer `ecmwf-kenya/2t`, Maps/Tiles `parameter-name=2t`, and the
  default the collection layer draws. EDR advertises the full descriptor
  and also takes the short name in `parameter-name`, keying the coverage by
  the name asked for (#1215). A descriptor without parentheses is the one
  name everywhere.
- **Units** come from each parameter's FMI newbase number, since a `.sqd`
  file carries no unit string (#1211): `Pressure` hPa, `Temperature` and
  `DewPoint` °C, `Humidity` and the cloud covers %, `WindSpeedMS`, `WindUMS`, `WindVMS` and the gusts m/s,
  `WindDirection` °, `Precipitation1h`, `Precipitation3h` and
  `PrecipitationAmount` mm. Values are served as stored, already in these
  units. Another number reports no unit, as do `MaximumTemperature` and
  `MinimumTemperature`, which FMI's GRIB converter fills with °C or Kelvin. The units drive the built-in
  per-parameter default styles, so a QueryData collection needs no `[wms]`
  palette for these parameters.

**Supported CRS:** WGS84, Stereographic, Rotated Lat-Lon.

#### QueryData Config Fields

| Field | Required | Default | Description |
|-------|----------|---------|-------------|
| `wms_parameter` | no | first param | Parameter to render for WMS. Matched by full name, short name in parens, or numeric ID. |
| `poll_interval_secs` | no | `30` | Directory poll interval in seconds (clamped to >= 1) |
| `max_runs` | no | `4` | Number of most-recent `.sqd` files to retain as model runs. Each file is keyed by its origin (analysis) time and exposed as an EDR instance and a `RasterInfo.reference_times` entry. Set `1` for latest-only (no history). |
| `level` | no | first level | The one vertical level the collection serves, by the value the file gives it, such as `850` in a pressure-level file. Maps and EDR read only this level; configure a collection per level to serve several. A file without the level does not load, and its error names the levels it has. |

#### QueryData Config Example

```toml
[[collections]]
id = "ecmwf-kenya"
title = "ECMWF Kenya Surface"
description = "ECMWF surface forecast for Kenya region"
data_path = "testdata/ecmwf-kenya"
engine_type = "querydata"
apis = ["edr", "wms", "maps", "tiles"]

[collections.querydata]
wms_parameter = "2t"
poll_interval_secs = 60

# No [collections.wms]: the parameter layers take the built-in defaults by
# unit (2t → temperature, msl → pressure), and the collection layer draws
# its default parameter, 2t, with that layer's style.
```

### Zarr

Cloud-native multidimensional arrays (Zarr V2/V3) with CF-conventions metadata. Implements `EdrEngine` (EDR position queries) and `MapEngine` (WMS/Maps/Tiles rendering) — one layer/parameter per data variable. The Zarr format and its codec pipeline (blosc/zstd/gzip/crc32c, sharding, transpose) are handled by the [`zarrs`](https://crates.io/crates/zarrs) crate; this engine adds CF semantics, the OGC domain mapping, the storage bridge, and the poll-and-swap lifecycle.

**Key characteristics:**
- **Multi-variable:** every geographic data variable in the store becomes a parameter (and a WMS/Maps/Tiles layer). Restrict with the `parameters` filter.
- **CF-conventions decoding:** CF time axis, CF packing (`scale_factor`/`add_offset`/`_FillValue`/`missing_value` plus the array's own Zarr fill value). A time axis is **required** (EDR PointSeries needs a `t`).
- **Storage:** plain local/S3/HTTP stores use `ds-storage`, caching full chunk objects (`cache_mb`). Icechunk owns its storage; the same setting bounds the compressed chunk ranges kept from it, and its requests and bytes are counted per collection.
- **Read memory:** `[memory.caches] zarr_read` limits admitted source working sets across Maps/WMS/Tiles and EDR, even for a tiny output image spanning a large native grid. The estimate includes native/typed/f64 buffers and window axes through sampling. Cold reads also reserve four native decode/index buffers, using full stored chunk shapes (including edge padding and forecast leads), and 256 KiB for the decompressors' own state. An Icechunk read decodes up to four chunks at once, those beside the first only while half the budget stays free, so one tile's extra chunks do not refuse another tile's first. Icechunk decoded-cache hits reserve only their pinned buffer capacity, retaining the exact cached bytes even if evicted during the read. Icechunk chunk reservations end after copying into the source window. Common codec layouts include metadata-derived encoded/intermediate/scratch headroom in cold admission; storage and codecs consume that allowance before reserving extra bytes. Unknown layouts and estimates that cannot fit use serial actual-size admission. Encoded full-object/range reads require a two-copy allowance before collection and retain it through retrieval, including compressed-cache reads. Numeric-variable gzip/zstd/Blosc outputs are bounded by their declared codec representation; bounded intermediate outputs acquire additional capacity allowances before allocation. Blosc validates frame/block sizes and partial ranges before native decoding. Its scratch allowance ends with each decoder call and can be reused by sequential calls; encoded/intermediate copies stay admitted through retrieval. Transport/internal storage buffers, persistent catalog metadata, resident caches, and API output buffers remain outside the estimate; this is not a total process-RAM limit. See [read-path details](docs/zarr-read-path.md).
- **EDR position queries** use bilinear interpolation; ascending/descending and irregular axes are handled via CF axis location.
- **Rendering** reads a 2-D spatial window covering the request bbox (+1 cell margin), then samples per output pixel (geographic/WebMercator) or via a coarse projection grid (projected output CRS — never per-pixel projection).
- **Shared downloads:** concurrent plain-Zarr requests for the same object and catalog generation share a download. Each waiter observes its own request deadline. Disabling retention (`cache_mb = 0`) or fetching an oversized object still lets callers already waiting share the result; later requests download it again.
- **Poll-and-swap:** plain-Zarr metadata, coordinates, and payload cache entries are refreshed on `poll_interval_secs`. A successful rebuild publishes a new catalog and render-cache version, including for same-timestamp corrections. Failed rebuilds keep the previous catalog. Object-store clients and the byte budget are shared across generations; `cache_mb = 0` disables retention.

Plain-Zarr generations isolate cache entries; they are not transactional snapshots. Retired readers can finish using cached objects and already sampled windows, but uncached reads (including reads whose objects were evicted) fail instead of refilling from newer data. The replacement catalog becomes visible before the previous generation is retired. Downloads crossing retirement are discarded. These interrupted reads return HTTP 503; Maps/WMS/Tiles include `Retry-After: 1`. Retry against the current catalog. Successful polls also invalidate caches when metadata appears unchanged, because payloads can change independently. In-place writes before publication can still be observed by active readers; publish stable stores or use Icechunk when updates require atomic consistency across objects.

**Supported grids:** geographic (WGS84 lat/lon) only. Projected metre axes are detected and skipped (not mistaken for degrees). A startup WARN fires for pathological chunk shapes (e.g. `time=1, lat=full, lon=full` — one full-domain chunk per timestep is bad for point/time-series queries; the engine still serves).

**Forecast (reference + lead) handling:** when a store has a CF `forecast_reference_time` axis (model run) **and** a `forecast_period`/lead axis (e.g. dynamical.org AIFS/GFS/ICON-EU), the engine uses the **latest run** and exposes valid time (= run + lead) as the time axis. Selecting older runs (EDR instances / WMS `reference_time`) is tracked in [#337](https://github.com/mrauhala/meteocore/issues/337).

**Units:** values are served in display units, as GRIB's, BUFR's and NetCDF's are: each array's CF `units`, in any spelling, goes through `ds_core::units::cf_display_conversion` (K as °C, Pa as hPa, kg m⁻² as mm, kg m⁻² s⁻¹ as mm/h, and CF's dimensionless `1` as % where the array's `standard_name` is a fraction: `relative_humidity` or any `…_area_fraction` or `…_area_fraction_in_atmosphere_layer`), on every API and on plain Zarr and Icechunk alike, and the converted unit is reported (legends, EDR, GetFeatureInfo). A unit without a rule, such as m/s, geopotential's m² s⁻², a store's `degree_Celsius`, or `1` with any other standard name or none, is served as stored. Layers without a style of their own take the per-parameter default their name and served unit select (see [Styling](#styling-shared-with-maps-and-tiles)).

#### Data Source Modes

| Mode | Config | Description |
|------|--------|-------------|
| Local directory | `data_path = "path/to/store.zarr"` | Local Zarr store root |
| Local/remote URL | `data_path = "s3://…"` or `"http(s)://…"` | Store root as a URL |
| S3 | `endpoint` + `bucket` + `path` | Store at `path` within the bucket |

`data_path` and the `endpoint`/`bucket` source are mutually exclusive.

#### Zarr Config Fields

| Field | Required | Default | Description |
|-------|----------|---------|-------------|
| `data_path` | * | — | Local store root directory, or an `s3://` / `http(s)://` URL. Mutually exclusive with `endpoint`+`bucket`. |
| `endpoint` | * | — | S3-compatible endpoint URL. Required with `bucket`. |
| `bucket` | * | — | S3 bucket name. Required when `endpoint` is set. |
| `path` | no | — | Store path within the bucket (S3); optional sub-path for a local `data_path`. Relative on every platform: no leading `/` or `\`, no drive such as `C:`, no `..`. |
| `zarr_version` | no | auto | Metadata version `2` or `3` (advisory — `zarrs` auto-detects). |
| `parameters` | no | all | Only expose these variables as parameters. |
| `poll_interval_secs` | no | `300` | Store re-read cadence in seconds. |
| `cache_mb` | no | `256` | Object-cache budget in MiB for plain Zarr; compressed payload budget for Icechunk. Shared across catalog generations; `0` disables retention. A number pins it; `{ min = …, max = … }` leaves it to the [memory plan](#cache-and-budget-sizes-memorycaches) within those bounds. |
| `icechunk` | no | — | `[zarr.icechunk]` table → read an Icechunk repo instead of plain Zarr (see below). Requires the `icechunk` feature. |

\* One of `data_path` **or** `endpoint`+`bucket` must be set.

#### Zarr Config Example (local)

```toml
[[collections]]
id = "zarr-era5-t2m-local"
title = "ERA5-like Surface Fields (Zarr V3, local)"
description = "Synthetic CF-conventions Zarr V3 store served from a local directory"
engine_type = "zarr"
apis = ["edr", "wms", "maps", "tiles"]

[collections.zarr]
data_path = "testdata/zarr-era5-t2m"   # store root; or s3://… / http(s)://…
zarr_version = 3
poll_interval_secs = 300
# parameters = ["t2m"]                  # optional — default is every variable

# One WMS/Maps/Tiles layer per variable, each on the default its name and
# served unit select; the collection's own layer draws `msl`, the first.
[collections.wms]
colormap = "pressure"
```

A committed fixture lives at `testdata/zarr-era5-t2m` (`msl` in Pa, `mtpr` in kg m⁻² s⁻¹, `t2m` and its packed copy in K, served in hPa, mm/h and °C); regenerate it with `cargo run -p engine-zarr --example gen_fixture`.

#### Icechunk

[Icechunk](https://icechunk.io/) is a transactional, versioned storage format for Zarr (used by the dynamical.org AIFS/GFS/ICON-EU public datasets). Adding a `[collections.zarr.icechunk]` table makes the source an Icechunk repository instead of a plain Zarr store — its presence selects the backend.

**Build requirement:** Icechunk support is **off by default** and gated behind the `icechunk` Cargo feature (it pulls in `icechunk` + `zarrs_icechunk`). Build with:

```bash
cargo build --release -p server --features icechunk
cargo run -p server --features icechunk
```

If a config sets `[collections.zarr.icechunk]` but the binary was built without the feature, the engine errors clearly at load.

**Details:**
- The repo location reuses `data_path` (local) or `endpoint`+`bucket`+`path` (S3); the table selects the **version** to read.
- The S3 backend uses Icechunk's `object_store` backend (not `aws-sdk-s3`), reusing the same crate `ds-storage` uses (keeps the icechunk feature's binary cost ~8 MB instead of ~28 MB).
- **Public datasets only.** Anonymous S3 access is used; there is no credential configuration.
- New snapshots on a branch are picked up on `poll_interval_secs`. Unchanged snapshots retain their catalog and caches; failed refreshes keep the previous snapshot and retry. In-flight queries remain pinned to their original snapshot.
- `cache_mb` bounds the compressed payload cache, the byte ranges read from the repository's chunk objects; `0` disables retention. The cache is MeteoCore's, not Icechunk's, whose own payload cache stays off: it reports no hits or occupancy. Chunk objects are immutable, so snapshot changes preserve payload reuse and invalidate rendered images, including corrections at existing times.
- Catalog builds load, on the background poll runtime and before the new snapshot is published, each variable's manifest and the shard indexes of the default run (a store without runs: of its latest time step), at most eight at once. The shard indexes stay with the catalog, at most 512 KiB of them per variable, so a cold inner chunk costs one request, for its own bytes. Shards of other runs join on their first read while the allowance lasts. Failures only log; a read then fetches what is missing. The loading stops after 30 seconds, while the previous snapshot keeps serving; the new one then publishes with what has loaded.
- EDR position, MULTIPOINT, area and trajectory queries fetch the cold inner chunks of all their variables together, at most eight at once, before decoding them one variable after another. Fetched ranges wait outside the payload cache until their decodes ask for them, then fill it as serial reads would, so its hits, admissions and evictions are unchanged. This covers inner chunks whose outermost codec is Blosc, gzip or zstd, in shards whose index is resident, at most one payload-cache shard's capacity staged at once across concurrent queries: a range that does not fit is refused, never made room for. A range no decode takes is dropped after 30 seconds. While fetched, a range takes memory from the read budget only while half of it stays free for requests; one refused is read by its decode as before. A MULTIPOINT response past the million-value cap fetches nothing ahead.
- `icechunk.decoded_cache_mb` separately bounds native decoded inner-chunk retention (default 256 MiB, `0` disables). Overlapping maps, pans, forecast leads, and EDR queries share chunks within a snapshot. Concurrent fills for the same chunk are coalesced; waiting observes each request's deadline and holds only its source reservation. On success, the waiter admits the returned buffer capacity; on owner failure, its replacement must acquire cold workspace and headroom before decoding. Snapshot and array identity prevent stale decoded reuse after corrections.
- Cache fills expand reads only for inner chunks up to 64 MiB that fit the configured budget. Larger chunks and shards with outer transforms use the existing partial-read path. The cache budget covers resident entries, including estimated overhead; it does not bound all active source/codec buffers. Plain mutable Zarr stores do not use this decoded cache.
- Icechunk reads up to four inner chunks concurrently through a shared four-worker pool, including when decoded retention is disabled. Source-memory admission includes encoded/codec headroom for common cold layouts and reduces concurrency when memory is tight. Unknown layouts and oversized estimates use serial actual-size admission; warm reads reserve their cached buffers. Single-chunk and entirely cached batches stay on the caller; plain Zarr and shards with outer transforms retain serial retrieval. Workers preserve request deadlines and finish before releasing reservations. Storage operations honor request deadlines; background operations have a 30-second timeout.
- Startup logs report effective inner chunk shapes and native sizes; `/metrics` exposes per-collection `zarr_decoded_cache_*` and `zarr_icechunk_payload_cache_*` hits, misses, bytes, and capacity, `zarr_icechunk_storage_requests_total` and `zarr_icechunk_storage_read_bytes_total`, `zarr_icechunk_prefetched_ranges_total`, `zarr_icechunk_staged_bytes` and `zarr_icechunk_preloads_stopped_total`, with Grafana panels. `/admin/cache-plan` lists the payload cache as `zarr_icechunk_payload_cache`. See [read-path measurements and remaining work](docs/zarr-read-path.md).

##### Icechunk Config Fields (`[collections.zarr.icechunk]`)

At most one of `branch` / `tag` / `snapshot` may be set; the default is the HEAD of branch `main`.

| Field | Required | Default | Description |
|-------|----------|---------|-------------|
| `branch` | no | `main` | Read the HEAD of this branch. |
| `tag` | no | — | Read this tag. |
| `snapshot` | no | — | Read this exact (immutable) snapshot id. |
| `decoded_cache_mb` | no | `256` | Native decoded inner-chunk cache in MiB, additional to `zarr.cache_mb`. `0` disables retention. Shared across the collection's readers and snapshots, with snapshot-specific keys. A number pins it; `{ min = …, max = … }` leaves it to the [memory plan](#cache-and-budget-sizes-memorycaches) within those bounds. |
| `region` | no | — | S3 region for the repo's object store (needed for AWS; ignored for local). |
| `force_path_style` | no | `true` | S3 path-style addressing. Set `false` for virtual-host style. |

##### Icechunk Config Example (public S3)

```toml
[[collections]]
id = "ecmwf-aifs-single-icechunk"
title = "ECMWF AIFS-single forecast (Icechunk)"
description = "ECMWF AIFS deterministic AI forecast, global 0.25°, Icechunk on public S3 (dynamical.org)"
engine_type = "zarr"
apis = ["edr", "wms", "maps", "tiles"]

[collections.license]
title = "CC-BY-4.0"

[collections.zarr]
endpoint = "https://s3.us-west-2.amazonaws.com"
bucket = "dynamical-ecmwf-aifs-single"
path = "ecmwf-aifs-single-forecast/v0.1.0.icechunk"
parameters = ["temperature_2m"]

# Presence of this table selects the Icechunk backend.
[collections.zarr.icechunk]
branch = "main"
region = "us-west-2"
# decoded_cache_mb = 256    # separate from the compressed payload cache

# temperature_2m is stored in °C: the temperature default, −90…50 °C.
[collections.wms]
colormap = "temperature"
```

Ready-to-use disabled examples ship in `collections.d/` (`ecmwf-aifs-single-icechunk.toml.disabled`, `noaa-gfs-icechunk.toml.disabled`, `dwd-icon-eu.toml.disabled`) — rename to drop `.disabled` and run with `--features icechunk`.

### Derived wind speed and direction

NWP sources often publish wind only as u and v components. GRIB, QueryData,
Zarr and NetCDF collections then also serve the speed and direction derived from
them (#897, `ds_core::wind`), named in the source's own vocabulary: ECMWF
`10u`/`10v` → `10si`/`10wdir`, `100u`/`100v` → `100si`/`100wdir` and
`u`/`v` → `ws`/`wdir`, wgrib2 `UGRD`/`VGRD` → `WIND`/`WDIR`, FMI
`WindUMS`/`WindVMS` → `WindSpeedMS`/`WindDirection`, and CF stores by
`standard_name` (`wind_u_10m` → `wind_speed_10m`, MEPS NetCDF `x_wind_10m` →
`wind_speed_10m`, `x_wind_pl` → `wind_speed_pl` per pressure level). `100wdir` is MeteoCore's
name, not an ECMWF short name: ECMWF's parameter database has no 100 m wind
direction, so it follows `10wdir`. The
speed is a WMS/Maps/Tiles layer with the built-in `wind_speed` style
(0–40 m/s; 0–80 m/s for MEPS's pressure-level `wind_speed_pl`, whose
components' default is ±80 m/s for the jet); the direction (where the wind
blows from, 0° = north) is served by EDR only. A parameter the collection already has is not derived again.

Direction needs to know whether u and v are earth- or grid-relative, and
that comes from the source: the GRIB2 resolution-and-component flag, the CF
standard name (`eastward_wind` vs `x_wind`). QueryData carries no flag and
follows FMI newbase's convention, components relative to the data's own
grid. Grid-relative components on a projected or rotated grid (LCC, polar
and oblique stereographic, Transverse Mercator, rotated lat/lon) are turned
to true north by the grid's convergence angle at each value's own position
before the direction is taken; the speed needs no turn. MEPS NetCDF's
`x_wind`/`y_wind`, grid-relative on its Lambert grid, get a direction that
way, at the surface and per pressure level. Components whose frame is
unknown, or grid-relative ones on a grid that is not conformal, get no
direction. The server logs, per u/v pair, what was derived or why not.
`derive_wind = false` turns it off for a collection.

### Derived geopotential height

Geopotential (m² s⁻²) and geopotential height (gpm) are two quantities:
geopotential is served as stored, and a GRIB, Zarr or NetCDF collection with
geopotential but no geopotential height at a level also serves the height,
geopotential ÷ g₀ (9.80665 m s⁻², #948, `ds_core::geopotential`). The source
must identify geopotential, by its GRIB parameter (0/3/4) or CF
`standard_name`, and state its unit as m² s⁻²; a name alone is not enough.
The height is named in the source's own vocabulary: ECMWF `z` → `gh`,
wgrib2 `GP` → `HGT`, and CF stores by inserting `height` after the
`geopotential` token (`geopotential` → `geopotential_height`, MEPS NetCDF
`geopotential_pl` → `geopotential_height_pl` per pressure level). It is a
WMS/Maps/Tiles layer with the built-in geopotential-height style (`viridis`,
0–21 000 gpm) and an EDR parameter with the CF `geopotential_height`
observed property, sampled from the geopotential at each pixel or point and
resolved in time, run and level as the geopotential is. A single-level
collection's surface geopotential gives the surface's height (terrain height
in gpm). Collections that ship the height at the level, such as the ECMWF
pressure levels' `gh` and GFS's `HGT`, get no second one. The server logs,
per geopotential, what was derived or why not.
`derive_geopotential_height = false` turns it off for a collection.

### Derived relative humidity and dew point

A GRIB, QueryData, Zarr or NetCDF collection that has the ingredients of
relative humidity or dew point at a level, but not the parameter, also
serves it (#898, `ds_core::moisture`):

| Derived | From, in order of preference |
|---|---|
| relative humidity, % | temperature and dew point; temperature and specific humidity on pressure levels |
| dew point, in the temperature's unit | specific humidity on pressure levels (temperature for the bound); temperature and relative humidity |

The ingredients must be at one level: `2t` pairs with `2d`, `t` at 850 hPa
with `q` at 850 hPa, never a single level with a pressure level. Specific
humidity needs the air's pressure, which is the level's own value on
pressure levels (hPa → Pa); at a single level it would be the surface
pressure (never mean sea-level pressure), and on model levels it needs the
hybrid coefficients, so neither is derived. Each ingredient is identified by
its GRIB parameter (0/0/0, 0/0/6, 0/1/1, 0/1/0), CF `standard_name` or FMI
number, and its unit is the one served: K or °C, % or CF `1`, kg/kg or g/kg.
An ingredient whose unit is unknown refuses the derivation.

Relative humidity is relative to liquid water at all temperatures, as WMO
defines it, and its title says so ("Relative humidity over water"); dew
point is over water by definition. Both use one formula, the
ECMWF IFS Tetens constants over water (611.21 Pa, 17.502, 32.19 K), so they
invert each other exactly. A native relative humidity a dew point is derived
from is taken as over water; a dew point prefers specific humidity, which
needs no such assumption (ECMWF's pressure-level `r` is over ice below
−23 °C). Relative humidity is clamped to 0–100 % and dew point to at most
the temperature; specific or relative humidity of zero or less gives 0 % and
no dew point.

The names follow the source's vocabulary: ECMWF `2t`/`2d` → `2r` and, on
pressure levels, `t`/`q` → `r` and `dpt`; ERA5 netCDF `t2m`/`d2m` → `r2`;
wgrib2 `TMP` with `DPT`, `RH` or `SPFH` → `RH`, `DPT`; FMI `Temperature`
with `DewPoint` or `Humidity` → `Humidity`, `DewPoint`; CF stores by
swapping the `air_temperature` token (`air_temperature_2m` →
`relative_humidity_2m`, `dew_point_temperature_2m`; MEPS
`air_temperature_pl` → `dew_point_temperature_pl` per pressure level).
Relative humidity is a WMS/Maps/Tiles layer with the built-in `humidity`
style (0–100 %), dew point one with the temperature style, and both are EDR
parameters with the CF `relative_humidity` / `dew_point_temperature`
observed property, computed from the ingredients sampled at each pixel or
point and resolved in time, run and level as they are. A quantity the
collection already has at the level (GFS's `RH` and `DPT`) is not derived
again. The server logs, per temperature's level, what was derived from what,
or why not. `derive_humidity = false` turns it off for a collection.

### Satellite

Geostationary satellite imagery (`engine_type = "satellite"`, epic #819). One collection is one satellite and sector; each `[[satellite.products]]` entry (an ABI band, or an L2 field such as cloud top temperature) is a parameter with **its own time axis**: WMS child layers advertise their own `time` dimension, and Maps/Tiles resolve `datetime` per `parameter-name`. The collection's temporal extent is the union.

Providers: `isatss` reads Himawari-9 AHI as the ISatSS tiles NOAA publishes on AWS (`s3://noaa-himawari9`, `AHI-L2-FLDK-ISatSS/%Y/%m/%d/%H%M/OR_HFD-…-M1C<band>-T<tile>_…nc`). There a scan is 88 tile files, mosaicked on ingest once all have arrived, and `product` is the sector, `HFD`. A bucket window may span at most 6 h of ten-minute scans; `collections.d/himawari9-fd.toml` is a runnable example. `goes-r` reads NOAA GOES-R ABI NetCDF-4 files as published on AWS (`s3://noaa-goes19`, `s3://noaa-goes18`), `<product>/%Y/%j/%H/OR_<product>-M<mode>[C<band>]_G<sat>_s<start>_….nc`. The engine lists one hourly prefix per hour of `time_window` (at most 24 h), downloads each new scan whole (newest first, a few per poll), and keeps it compressed in memory. Renders decode only the 24-row strips they touch, or sample a 4× overview built at ingest when zoomed out. Scan times are keyed on the scan's start **minute** (a full-disk scan starts ~20 s past its ten-minute slot), and a request snaps to the latest scan at or before it.

`gk2a` reads KMA GK2A AMI L1B NetCDF-4 as NOAA republishes it (`s3://noaa-gk2a-pds`, `AMI/L1B/FD/%Y%m/%d/%H/gk2a_ami_le1b_ir105_fd020ge_<%Y%m%d%H%M>.nc`, one ~35 MB file per ten-minute scan, keyed on the nominal slot in its name). The files are not CF. The grid comes from their CGMS navigation attributes (`cfac`/`lfac`/`coff`/`loff`), and the stored counts are calibrated to brightness temperature (K) on ingest from each file's own coefficients. Set `product = "FD"`, `band = 13` and `variable = "image_pixel_values"`. Only band 13 (IR105) is served: the calibration needs each channel's central wavenumber, which the files do not carry, and only IR105's is sourced. Other bands are refused at load. `collections.d/gk2a-fd.toml` is a runnable example.

The projection is `Crs::Geostationary` (PROJ `geos`): points behind the Earth have no projection, so the rendered disk ends at the limb, and extents come from the limb. GOES-West's, Himawari-9's and GK2A's cross the antimeridian and are advertised `west > east` (GOES-West about 142°E → 56°W, GK2A about 47°E → 151°W). WMS keeps that in `EX_GeographicBoundingBox`, and its CRS:84 `BoundingBox` spans every longitude. Tiles `tileMatrixSetLimits` take every column. WMS, Tiles and OGC API Maps render across the seam; Maps reads a `bbox` with west > east as a box crossing the antimeridian (#828).

```toml
[satellite]
provider = "goes-r"
endpoint = "https://s3.us-east-1.amazonaws.com"   # public bucket, unsigned
bucket = "noaa-goes19"                            # or data_path = "<local mirror>"
time_window = "-PT1H"                             # required for a bucket, ≤ 24 h
poll_interval_secs = 60

[[satellite.products]]
parameter = "ir_10_3"                             # ^[a-z0-9_]+$
title = "IR 10.3 µm brightness temperature"       # feeds parameter_defaults
unit = "K"                                        # declared: styles resolve at load
product = "ABI-L2-CMIPF"                          # full-disk cloud and moisture imagery
band = 13                                         # ABI band for per-band products
variable = "CMI"                                  # the NetCDF field

[[satellite.products]]
parameter = "cloud_top_temperature"
title = "Cloud top temperature"
unit = "K"
product = "ABI-L2-ACHTF"
variable = "TEMP"
```

#### RGB composites

An RGB composite is a layer of its own, next to the product parameters: each channel stretches one product, or the difference of two, over a range. Its time axis holds only the scans every product it reads has, and a composite always draws its channels from one scan. It has no numeric values of its own, so EDR does not serve it. A composite reads products of the same collection, so configure every band it needs under `[[satellite.products]]`.

A composite is either a built-in recipe or its own red, green and blue channels. A recipe:

```toml
[[satellite.composites]]
name = "airmass"                                  # ^[a-z0-9_]+$, not a product parameter
recipe = "airmass"                                # or "night_microphysics"
# title = "Airmass RGB"                           # optional, defaults to the recipe's title
```

A recipe reads bands by their number: every band it needs must be a `[[satellite.products]]` entry with that `band`, in `K`, and the parameter names are free. The recipes are satpy's ABI and AHI adaptations, and the provider picks the instrument, `goes-r` ABI and `isatss` AHI. Bands: 7 = 3.9 µm, 8 = 6.2 µm, 10 = 7.3 µm, 12 = 9.6 µm, 13 = 10.3/10.4 µm, 14 = 11.2 µm, 15 = 12.3/12.4 µm. Every channel has gamma 1, and a range whose first value is larger inverts the channel.

| `recipe`, title | Instrument | Red | Green | Blue | Bands |
|---|---|---|---|---|---|
| `airmass`, Airmass RGB | ABI | 8 − 10, −26.2 to 0.6 K | 12 − 13, −43.2 to 6.7 K | 8, 243.9 to 208.5 K | 8, 10, 12, 13 |
| `airmass`, Airmass RGB | AHI | 8 − 10, −26.2 to 0.6 K | 12 − 14, −43.2 to 6.7 K | 8, 243.9 to 208.5 K | 8, 10, 12, 14 |
| `night_microphysics`, Night Microphysics RGB | ABI | 15 − 13, −6.7 to 2.6 K | 13 − 7, −3.1 to 5.2 K | 13, 243.55 to 292.65 K | 7, 13, 15 |
| `night_microphysics`, Night Microphysics RGB | AHI | 15 − 13, −4 to 2 K | 14 − 7, 0 to 10 K | 13, 243 to 293 K | 7, 13, 14, 15 |

Sources: satpy's [`composites/abi.yaml`](https://github.com/pytroll/satpy/blob/main/satpy/etc/composites/abi.yaml) and [`composites/ahi.yaml`](https://github.com/pytroll/satpy/blob/main/satpy/etc/composites/ahi.yaml) for the bands, and [`enhancements/abi.yaml`](https://github.com/pytroll/satpy/blob/main/satpy/etc/enhancements/abi.yaml), [`enhancements/ahi.yaml`](https://github.com/pytroll/satpy/blob/main/satpy/etc/enhancements/ahi.yaml) and [`enhancements/generic.yaml`](https://github.com/pytroll/satpy/blob/main/satpy/etc/enhancements/generic.yaml) for the ranges. The ABI values match the CIRA/RAMMB quick guides for the [Air Mass](https://rammb.cira.colostate.edu/training/visit/quick_guides/QuickGuide_GOESR_AirMassRGB_final.pdf) and [Nighttime Microphysics](https://rammb.cira.colostate.edu/training/visit/quick_guides/QuickGuide_GOESR_NtMicroRGB_Final_20191206.pdf) RGBs. For AHI, satpy reads band 14 where JMA's Himawari quick guides for [Airmass](https://www.jma.go.jp/jma/jma-eng/satellite/VLab/QG/RGB_QG_Airmass_en.pdf) and [Night Microphysics](https://www.jma.go.jp/jma/jma-eng/satellite/VLab/QG/RGB_QG_NightMicrophysics_en.pdf) read band 13 with ranges of their own; MeteoCore follows satpy. The table lives in `ds_core::satellite_recipes`.

A recipe composite fails the load, and the message names the fix, when:

- it also sets `red`, `green` or `blue`;
- a band it reads has no product, or two;
- a band's product declares a unit other than `K`, such as an L1b radiance;
- the recipe name is unknown; the message lists the known ones;
- the provider serves no ABI or AHI brightness temperatures.

`collections.d/goes19-fd-rgb.toml` is a runnable GOES-19 example with both recipes over bands 7, 8, 10, 12, 13 and 15. Six bands are a lot of data: ~135 MB per scan, ~810 MB an hour. In memory each scan takes ~157 MB of the `[memory.caches] satellite_frame` cache that every satellite collection shares, so next to the other satellite examples raise it to 2048. Its window is 30 minutes.

To add the recipes to `goes19-fd` or `goes18-fd` instead, add `ABI-L2-CMIPF` products for bands 7, 8, 10, 12 and 15 next to band 13, with `variable = "CMI"`, and the two `[[satellite.composites]]` entries. For `himawari9-fd`, add `HFD` products for bands 7, 8, 10, 12, 14 and 15 next to band 13, with `variable = "Sectorized_CMI"`: satpy's AHI recipes read band 14 too. Each added band is another whole download per scan, ~20–26 MB.

Or write the channels out. Here is Airmass with EUMETSAT's original SEVIRI ranges:

```toml
[[satellite.composites]]
name = "airmass_eum"                              # ^[a-z0-9_]+$, not a product parameter
title = "Airmass RGB, EUMETSAT ranges"            # optional, defaults to the name
red = { parameter = "wv_6_2", minus = "wv_7_3", min = -25.0, max = 0.0 }
green = { parameter = "ir_9_6", minus = "ir_10_3", min = -40.0, max = 5.0 }
blue = { parameter = "wv_6_2", min = 243.0, max = 208.0 }
```

| Channel key | Required | Meaning |
|---|---|---|
| `parameter` | yes | Product parameter the channel reads |
| `minus` | no | Product parameter subtracted from `parameter`, for a band difference |
| `min` | yes | Value that gives intensity 0 |
| `max` | yes | Value that gives full intensity; `min > max` inverts the channel, so colder is brighter |
| `gamma` | no, `1.0` | `intensity = stretch ^ (1 / gamma)`: above 1 brightens the low end |

Without a `recipe`, `red`, `green` and `blue` are all required. `min` and `max` must be finite and differ, and `gamma` must be finite and above 0. An unknown key in a composite is a load error too, so a misspelt `minus` or `gamma` cannot silently change the picture.

Requesting a composite:

- **WMS**: `LAYERS=goes19-fd/airmass`, a child layer of the collection next to the products, with its own `time` dimension and one style, `default`. `GetLegendGraphic&LAYER=goes19-fd/airmass` returns the channel list, as an image or as JSON.
- **Maps and Tiles**: `parameter-name=airmass` on the map, map tile and legend routes, default style only. The collection's `parameter_names` lists the composite with no unit, a `description` of its channels and its own `extent.temporal`.
- **`/preview`**: the parameter picker lists the composites, marked `"composite": true` in the manifest.

`TIME`/`datetime` resolve to the latest scan every band has, at or before the requested instant, and all bands are read from that scan. A newer scan of one band does not change the frame until every band has it. A composite with no shared scan renders an empty image.

EDR serves position (the pixel's time series), area and radius. A response's time axis is the union of the selected products' scans, null where a product has none, and `parameter_names` gives each product its own `extent.temporal`.

Bandwidth: each scan is downloaded whole (GOES band 13 ~24 MB, cloud top temperature ~30 MB, GK2A IR105 ~35 MB per 10 minutes), and startup ingests the whole window. `collections.d/goes19-fd.toml` (GOES-East) and `collections.d/goes18-fd.toml` (GOES-West) are runnable examples, and `collections.d/goes19-fd-rgb.toml` adds the RGB composites. Brightness temperature and cloud top temperature (unit K) take the `ir_bt_enhanced` palette by default.

Memory: every scan in a collection's `time_window` stays in memory, in the `[memory.caches] satellite_frame` cache that all satellite collections share, which must hold their windows together. [`/admin/cache-plan`](#memory-and-caches) reports that sum as the cache's demand, each collection's scans and scan size as its inputs, and the size to set. For scale: `goes19-fd` and `goes18-fd` with band 13 and cloud top temperature over `-PT2H` hold ~650 MB each, `himawari9-fd` with band 13 ~330 MB, and `gk2a-fd` (IR105, ~39 MB a scan) over `-PT1H` ~250 MB. A scan leaves memory when it leaves the window. While the windows fit, a scan the cache evicted is downloaded again by the next poll, a few per poll, before a request needs it. When they do not fit, re-downloading would only evict another scan in a window, so the polls stop, and the server logs one WARN naming every collection's window, the cache size and the size it suggests. A request for a scan not in memory then downloads it within its render deadline, a Himawari scan being 88 files, and an animation's older frames can return 503. `/metrics` reports `satellite_frame_window_bytes` and `satellite_frame_window_resident_bytes` per collection and `satellite_frame_reingests_total`.

#### GMGSI global mosaic

`gmgsi` reads NOAA's Global Mosaic of Geostationary Satellite Imagery (`s3://noaa-gmgsi-pds`, `GMGSI_<product>/%Y/%m/%d/%H/GLOBCOMP…_s<start>_….nc`): one global file per hour, ~8 km, 72°S to 72°N at every longitude, composited from GOES-East, GOES-West, Meteosat-10, Meteosat-9 and Himawari-9. It is the quickest worldwide layer that includes Europe. `product` is the mosaic: `LW` (longwave IR, ~7.4 MB), `SW` (shortwave IR), `WV` (water vapour, ~3.4 MB) or `VIS`; it takes no `band`, and `variable` is `data`. Files are published ~35–45 minutes after the hour, so a bucket window must reach back past the latest published hour.

- **Values are 8-bit display counts, not physical units.** The file says `units = "K"`, but its values are the mosaic's 0–255 grey levels: high is cold (IR) or moist (water vapour). Declare `unit = "1"` and style them on a grey ramp over 0–255. They are for display, not for measurement or composites. EDR serves the counts.
- **The grid** is spherical Web Mercator (EPSG:3857, `native_crs` `"EPSG:3857"`). The file has no grid mapping, only 2-D lat/lon arrays, so the engine recognises a regular global Mercator grid from them when it ingests a file, and refuses the file otherwise.
- **The seam at 180°** renders continuously, including views that wrap the world and projected views. The 4999 columns fall 0.38 px short of 360°, and that sliver reads the nearer edge column.

```toml
[satellite]
provider = "gmgsi"
endpoint = "https://s3.us-east-1.amazonaws.com"
bucket = "noaa-gmgsi-pds"
time_window = "-PT3H"                             # past the latest published hour
poll_interval_secs = 300

[[satellite.products]]
parameter = "ir_longwave"
title = "Longwave IR (display counts)"
unit = "1"
product = "LW"
variable = "data"

[wms]
colormap = "grayscale"                            # 0 black … 255 white
min = 0.0
max = 255.0
```

`collections.d/gmgsi-global.toml` is a runnable example with longwave IR and water vapour.

### NetCDF

Gridded CF-NetCDF data (`engine_type = "netcdf"`, #1067), served through WMS, OGC API Maps and Tiles, and OGC API EDR. One collection is one file family, such as MET Norway's MEPS surface files, one per lead time: every file carries the collection's variables on one grid. The files lie in a local directory, or on an HTTP server that is read in place (below). Each variable is a layer: a WMS child layer `coll/<variable>`, Maps/Tiles `parameter-name=<variable>`.

- **Times come from the files.** Each file's valid times are its `time` axis and its model run its `forecast_reference_time`. Runs are the WMS `reference_time` dimension: a map draws from the newest run whose steps span the requested time, so a newer run still arriving does not hide an older one, and a pinned run draws from that run or fails. Files without `forecast_reference_time` form one timeline without runs. File names only select the files and order the opening (`filename_template`, with `{run}` and `{lead}` as in ds-storage's discovery, default `*.nc`), and global time attributes are never read.
- **Grids:** 1-D latitude/longitude, or 1-D projected x/y in metres with a CF `grid_mapping` (`lambert_conformal_conic`, as MEPS; `geostationary`; `polar_stereographic`, by `standard_parallel` or `scale_factor_at_projection_origin`; `lambert_azimuthal_equal_area`; `transverse_mercator`). The grid mapping states its earth figure, never assumed WGS84; polar stereographic, azimuthal equal-area and transverse Mercator grids are served on WGS84 (or GRS80) only, not on a sphere. A grid around a pole advertises an extent reaching it. Rows stored south to north are drawn north-up. A projected grid has no `storageCrs`: its native CRS has no OGC URI. The extent's `meteocore:nativeGrid` member describes it, with its WKT2 ([native grid](#collection-metadata-native-grid)).
- **Curvilinear grids** (#1174): fields whose CF `coordinates` name 2-D latitude and longitude (known by `standard_name` or `degrees_north`/`degrees_east` units, never by name), on axes that are neither 1-D latitude/longitude nor projected x/y with a `grid_mapping`, as ocean, sea-ice and regional products carry them. Where a file has both, the axes win (MEPS's 2-D arrays stay unread). Each point is placed by an inverse lookup over the grid's nodes: the nearest node from a k-d tree built once per collection (17 bytes per node), then the position inside the cell around it, made only at a map's coarse projection grid nodes and once per EDR point, so the antimeridian and the poles need nothing special. Outside the grid's footprint is empty; its extent comes from the outer cell edges and reaches a pole it holds. It has no CRS (`native_crs` `curvilinear`: no `storageCrs`, no native grid description), and grid-relative wind gives nothing on it. Each file's 2-D arrays are read whole when it is opened: a later file whose nodes differ is skipped. `collections.d/netcdf-curvilinear-local.toml` is a runnable example on a synthetic grid around the North Pole (`testdata/netcdf-curvilinear`).
- **Fields** have one level, or levels on one pressure axis. A single level is identified by its coordinate (2 m, 10 m), never its dimension name. A pressure axis is a dimension whose coordinate's units are a pressure (CF: `hPa`, `Pa`, `mbar`, …), unless it is a parametric coordinate (`formula_terms`, or a hybrid `standard_name`); its levels, in hPa (converted from Pa where the file stores Pa), are the collection's vertical axis (see **Pressure levels** below). Any other axis of several values (height above ground, hybrid model levels) is not served. Files with an ensemble axis are read at `member`. Packed values are unpacked, and `_FillValue`, `missing_value` and NaN are transparent. Values are served in display units, converted from the files' (see below).
- **The first file fixes the layout:** its variables (the `variables` allowlist, else every variable on its grid) and its grid. A later file missing one, on another grid or on other pressure levels, is skipped with a WARN. A file replaced in place is read again, and tiles drawn from it before are not served again.
- **Files stay open** while the collection keeps them: the newest `max_runs` runs, at most `max_files` files. In a local directory the newest run does not count toward `max_runs` while its files still arrive, until none has been added or rewritten for 30 minutes, so a new run's first files drop no complete run; one run more is open meanwhile. Requests read one 2-D field per layer and time through a field cache shared by every NetCDF collection (`[memory.caches] netcdf_field`), never the whole file.

```toml
[netcdf]
data_path = "testdata/meps-netcdf"                    # local directory, not recursive
filename_template = "meps_sfc_{lead}_%Y%m%dT{run}Z.nc"  # default: names ending in .nc
variables = ["air_temperature_2m", "air_pressure_at_sea_level", "precipitation_amount_acc"]
max_runs = 4                                          # default 4
# max_files = 1024                                    # default 1024
# member = 0                                          # ensemble member, default 0
# derive_per_step = true                              # precipitation_amount from precipitation_amount_acc
poll_interval_secs = 60

[netcdf.titles]                                       # layer titles, else each file's long_name
precipitation_amount_acc = "Precipitation accumulated since run start"
```

`apis` defaults to `["edr"]`; the examples serve all four, `["edr", "wms", "maps", "tiles"]`. The collection reads its directory when it loads; one loaded over an empty directory gains its layers and their styles within 30 s of the poll that finds its first files. `collections.d/meps-netcdf-local.toml` is a runnable example on a committed sample of seven MEPS files (every 100th grid point of two runs). Values are served in display units, as GRIB's and BUFR's are: each variable's CF `units`, in any spelling, converted after sampling on every API (K as °C, Pa as hPa, kg m⁻² as mm, kg m⁻² s⁻¹ as mm/h, and CF's `1` as % where the `standard_name` is a fraction: `relative_humidity` or any `…_area_fraction` or `…_area_fraction_in_atmosphere_layer`, so MEPS's relative humidity and cloud cover are in %), and reported in the converted unit; a unit without a rule, such as m/s, geopotential's m² s⁻², or `1` with any other standard name or none, is served as stored. Layers the example does not style take the per-parameter default their name and served unit select (see [Styling](#styling-shared-with-maps-and-tiles)).

**Remote files.** An `http(s)://` `data_path` is a server whose files are found by name and read in place, never downloaded whole: by HTTP range from a file server that cannot be listed, or through OPeNDAP (`access = "opendap"`, below), as thredds.met.no serves MEPS since 2026-10-22.

- **Finding the files:** each poll HEADs the names `prefix_pattern` and `filename_template` give for every run in `time_window` (`{run}` is the run hour, `{lead}` each of `leads`). A run not out yet costs one HEAD, its first lead's; once that exists the other leads are HEADed. A file is used once two polls see the same size and `Last-Modified`, or once it is `min_age` old, and a run is served when all its leads are, or `run_grace` after its first appeared, without the missing ones (WARN). A served file is HEADed again every 30 min to catch a replacement.
- **THREDDS catalogs (`catalog_url`):** a THREDDS server's `catalog.xml` lists each file of a directory with its size and modification time. With `catalog_url`, the `catalog.xml` of `data_path`'s directory, the catalogs answer for the files the template names in place of the HEADs: the template fields stay required and still pick the files, and the settling and run rules above are unchanged. A poll reads the catalog of each run directory it checks, reached once from `catalog_url` through the `catalogRef`s that lead to the runs in `time_window` (never the rest of the server, at most 64 catalogs a poll) and read directly afterwards. Catalogs round sizes (`167.8 Mbytes`), so each file listed is HEADed once for the exact size every range read is checked against, and again only when its catalog entry changes or a read finds it replaced. THREDDS streams catalogs chunked, without `Content-Length`; they are read whole all the same, at most 16 MiB each, through the host's request limit and back-off like every request. `collections.d/meps-netcdf-thredds-catalog.toml.disabled` is the MEPS surface family found this way.
- **Reading:** opening a file reads its first 1 MiB in one request (MEPS keeps all its metadata there) and a few 64 KiB blocks of its chunk indexes; a field is one request for its compressed chunk (~1.5 MB). Both are cached: metadata blocks (`[memory.caches] netcdf_block`), compressed chunks (`[memory.caches] netcdf_chunk`), decoded fields (`[memory.caches] netcdf_field`). Every request is conditional on the version opened: a file replaced on the server answers 503, has what was read from it dropped, and is opened again by the next poll.
- **Requests:** at most 8 go to one host at once, over every collection on it, and a poll's take at most 2 of them. A request waiting for one counts against its deadline. A cold field a render cannot fetch within its 3 s still lands in the cache: its fetch carries on without the request, so the next request draws it.
- **Load:** the collection opens the newest run when it loads, for at most 15 s, and its poll loop opens the rest at once. `prewarm_variables` fetches the newest run's fields of those variables on every poll, before any request: about 100 MB per MEPS variable and run (272 MB through OPeNDAP).
- **OPeNDAP (`access = "opendap"`, #1264):** the files are read through a DAP2 server, `data_path` being its directory (`…/thredds/dodsC/…`), and found through the THREDDS catalogs, so `catalog_url` is required, the catalogs' `OpenDAP` service naming the files. Opening a file reads its `.dds` and `.das` (variables, shapes, CF attributes) and one `.dods` of its scalars and 1-D coordinates, about 158 KB for a MEPS sfc file; a field is one `.dods` of exactly its hyperslab, 4.06 MB for a MEPS field, uncompressed (THREDDS ignores `Accept-Encoding` there), kept in `[memory.caches] netcdf_chunk`. An EDR or GetFeatureInfo query reads only the window of each field it samples (#1171): a point's 2 × 2 cells are 428 bytes, so a 67-lead position series is about 29 KB per variable instead of 272 MB, with the values the whole field gives; a window over half the field, or a field already cached whole, reads the whole field. The levels a query asks of one variable at one step are one request, the hyperslab over the stored levels from the lowest asked to the highest: a 2 × 2 window took about 0.27 s at one level and 0.53 s at all 13 MEPS pressure levels (measured from a server's network, 2026-10-24), so a 13-level series over a 67-lead run is 67 requests, not 871. Levels far apart over a wide window, and a Z trajectory whose levels sample cells far apart, are read level by level. The windows of several variables at one step are one request too (#1274), up to 16 planes (variables × levels) each: a request took about 0.25 s plus 0.016 s per plane, so a six-variable surface meteogram over a 67-lead run is 67 requests, not 402. A request is cached under its whole constraint, so a query of a subset of its variables makes requests of its own. Nothing is HEADed: a file's version is its catalog entry, and a file whose entry changes is opened again. THREDDS sends no `Last-Modified` with DAP replies, so a file replaced between polls is found by the next poll that sees its catalog entry change; a read that finds the file gone (404) answers 503 and has the next poll read its catalog again. The decode budget, the EDR query caps, the 3 s render deadline with fills that carry on, and the host's request limit and back-off apply as to range reads. DAP2 only, remote only.

```toml
[netcdf]
data_path = "https://thredds.met.no/thredds/fileServer/meps25epsarchive/"
prefix_pattern = "%Y/%m/%d/{run}/member_00/"          # {run}: the run hour
filename_template = "meps_sfc_{lead}_%Y%m%dT{run}Z.nc"
run_hours = [0, 3, 6, 9, 12, 15, 18, 21]               # required
leads = [0, 1, 2]                                      # {lead}; the first is the run's sentinel
time_window = "-PT12H"                                 # required: runs probed
variables = ["air_temperature_2m"]
# min_age = "PT10M"                                    # a file this old is used at once
# run_grace = "PT30M"                                  # serve a run missing leads after this
# prewarm_variables = ["air_temperature_2m"]           # ~100 MB per MEPS variable and run
# catalog_url = "https://thredds.met.no/thredds/catalog/meps25epsarchive/catalog.xml"  # THREDDS catalogs in place of HEADs
# access = "opendap"                                   # read through OPeNDAP: data_path …/thredds/dodsC/…, needs catalog_url
```

`collections.d/meps-netcdf-thredds.toml.disabled` is the MEPS surface family, control member, all 67 leads, with its traffic stated, measured over a laptop link: about 1.2-1.3 MB of metadata per file serving one or two variables, some 125 MB per run serving its eight (1 GB a day at eight runs), and one ~1.5 MB request per field first drawn. Each kept file holds about 820 KB of parsed metadata, so the example keeps `max_runs = 2`: 67 leads × 2 runs is some 110 MB. It ships disabled; a local mirror of the files, served from a directory, is the fallback should the fileServer change. Since 2026-10-22 thredds.met.no answers 403 to every fileServer read of MEPS: `collections.d/meps-netcdf-opendap.toml.disabled` and `meps-netcdf-pl-opendap.toml.disabled` read the same families through OPeNDAP, with their traffic stated (158 KB of metadata per sfc file, 23 KB per pl file, 4.06 MB per field first drawn).

**EDR and GetFeatureInfo.** Position (one point or several), area, radius, trajectory and cube, each model run an EDR instance; the WMS layers answer GetFeatureInfo through the position query. A position series is every step of the newest run without `datetime`, or the steps in the window of the run EDR selects as for GRIB; an instant is the step at exactly that time, and a window without one is a 404, which a `datetime` list skips. An area is a CRS84 grid over the polygon's bbox at the grid's mean cell size in degrees while the response fits 1 M values, evenly coarser past it (the domain's `meteocore:resolution` member says so), without `datetime` the step a map without `TIME` draws. Every point and area cell is projected onto the grid once (an area of more than 256 × 256 cells over a projected or curvilinear grid through the map's coarse coordinate map) and sampled as the map draws it. Each field is read once per query for all its points, four reads at a time, and not kept in the field cache, so a series does not evict the frames being drawn; a remote field's chunk is, and a read that outlives the 30 s query deadline still lands there, so a retry makes progress. Through OPeNDAP the levels of one variable at one step are one read, and the windows of a step's variables one request of up to 16 planes. Two caps are checked from the metadata before any read: a query decodes at most `MC_NETCDF_EDR_QUERY_MB` and makes at most `MC_NETCDF_EDR_QUERY_READS` reads. Read whole, by default one parameter over one MEPS run as the client sees it, including a derived wind speed, which reads both of its components, and a per-step precipitation, which reads its accumulation at the step before each step as well; through OPeNDAP, also a meteogram of up to 16 surface parameters, or every pressure level of one parameter or a derived wind speed, over a run. A query whose points all lie off the grid is a 404 and reads nothing. A trajectory (`LINESTRING`, `Z`, `M` or `ZM`) is densified to about one sample per source cell, each sample read like a position: a 2-D or Z path over a position query's steps, an M path over the run that covers its earliest time. A cube is a CRS84 grid over its bbox with a `t` axis and, on pressure levels, a `z` axis, its native cells an area's, never coarsened, each cell read like a position. Both decode only the fields they sample, and the query caps count exactly those. See `crates/api-edr/README.md`.

**Pressure levels.** A collection has one vertical axis, so a family on pressure levels, such as MEPS's per-lead `pl` files (13 levels, 1000 to 50 hPa), is a collection of its own, apart from the surface family. Its levels are `VerticalKind::Pressure` in hPa, listed bottom first (the largest pressure first): the WMS `ELEVATION` dimension (`units="hPa"`), Maps/Tiles `elevation` and EDR `z`, matched exactly, so a level the collection lacks is a 400 (on WMS GetMap, the error image). A map without one draws the first, bottom level, and GetFeatureInfo reports and reads that level. EDR `z` takes a level, a list, an interval or `Rn/min/step`, and without `z` reads every level: one level is a `PointSeries` with a one-value `z` axis, several a `VerticalProfile` per step; an area puts the levels on a `z` axis (`[t, z, y, x]`). Each level is a field of its own, read, cached and counted by the query cap alone, so name the levels a query needs. With an allowlist every listed variable must be on the same levels; without one the largest group of the first file's fields on the same levels wins, single-level fields on a tie. Height above ground and hybrid model levels are not served. `collections.d/meps-netcdf-pl-local.toml` is a runnable example on a committed sample (`testdata/meps-netcdf-pl`: five MEPS pl files at 1000, 850, 500 and 300 hPa); `collections.d/meps-netcdf-pl-thredds.toml.disabled` reads the family from thredds.met.no, with its traffic stated: 1.23 MB of metadata per file measured serving one variable, about 1.5 MB serving the example's five, ~1.4 MB per field first drawn, and a field is one variable at one level, 13 per variable and lead. `prewarm_variables` fetches the bottom level only.

**Derived wind.** u/v components that their CF `standard_name` identifies give a wind speed on every API: MEPS's `x_wind_10m`/`y_wind_10m` give `wind_speed_10m`, and on pressure levels `x_wind_pl`/`y_wind_pl` give `wind_speed_pl`, both components read at the one level asked for. MEPS's components are relative to its Lambert grid: EDR also serves their direction, `wind_direction_10m` and `wind_direction_pl`, each value's components turned to true north by the grid's convergence where it is (#897); `derive_wind = false` turns it off.

**Derived geopotential height.** A variable whose `standard_name` is `geopotential` is served as stored, in m² s⁻², and gives its height in gpm on every API: MEPS's `geopotential_pl` gives `geopotential_height_pl`, read at the one level asked for (#948); `derive_geopotential_height = false` turns it off.

**Derived dew point.** A temperature and relative humidity that their CF `standard_name` identifies at one level give the dew point, in the °C the temperature is served in, on every API: MEPS's `air_temperature_2m`/`relative_humidity_2m` give `dew_point_temperature_2m`, and on pressure levels `air_temperature_pl`/`relative_humidity_pl` give `dew_point_temperature_pl`, read at the one level asked for; a `dew_point_temperature` gives the relative humidity, and a `specific_humidity` on the pressure axis both (#898); `derive_humidity = false` turns it off.

**Per-step precipitation.** A variable named `<name>_acc` in kg m⁻² or mm, MET Norway's accumulation since the run start, also gives `<name>`, the amount of each step: MEPS's `precipitation_amount_acc` gives `precipitation_amount`, titled `Precipitation amount (1 h accumulation)`, in mm. It is the accumulation at the step less the accumulation at the run's step before, clamped at zero, and a run's first step, which has none before it, is its own accumulation. It has the accumulation's runs and steps on every API (WMS layer `coll/precipitation_amount`, Maps/Tiles `parameter-name=precipitation_amount`, every EDR query: along a trajectory each sample takes its own step's step before) and the per-step precipitation style, `precipitation` over 0–50 mm. Each of the two fields is sampled and converted before they are differenced, so a pixel and an EDR value agree, and each lead's field is read once: the step a map just drew is the next step's step before. When the steps differ in length, as in a run missing a lead, the title gives the shortest and longest. An `_acc` in another unit is not derived, nor one whose `<name>` the files carry; `derive_per_step = false` in `[netcdf]` turns it off.

Not yet: height-above-ground and hybrid model-level axes, and per-variable file layouts.

### Station symbol layers

CSV, BUFR and PostGIS station collections can serve one WMS/Maps/Tiles layer
per parameter, each station a marker coloured by its latest value
([#1063](https://github.com/mrauhala/meteocore/issues/1063),
[#1204](https://github.com/mrauhala/meteocore/issues/1204)). The section is
`[collections.csv.map]`, `[collections.bufr.map]` or
`[collections.postgis.map]`, the same keys and defaults for all three:

```toml
[[collections]]
id = "weather"
title = "Finnish Weather Observations"
description = "Hourly weather observations"
data_path = "testdata/weather.csv"
apis = ["edr", "features", "wms", "maps", "tiles"]

[collections.csv.map]    # optional; the defaults are shown
max_age = "PT1H"         # a frame shows each station's latest value in [TIME - max_age, TIME], at most P7D
time_step = "PT10M"      # frames every step over the newest 6 h of data; a TIME floors to its step (PT1M–PT6H)
marker_size = 6          # disc diameter in output pixels (1–64)
draw_missing = false     # true: stations without a value as markers in the palette's nodata_color
```

- **On.** The layers are on when `apis` lists `wms` or `maps`, or the
  section is present. For CSV and BUFR `tiles` turns them on too; a PostGIS
  station collection that lists only `tiles` keeps its vector tiles alone.
  A section without a map API in `apis` is a load error.
- **Layers.** One per parameter, `weather/temperature` in WMS and
  `parameter-name=temperature` in Maps and Tiles, styled with `[wms]` and
  `[[wms.parameters]]` like a raster layer; without a style a layer takes
  the built-in default its name and unit select. Where markers overlap,
  the value farthest from the middle of the layer's default style range is
  on top. Layers are `queryable="0"` in WMS.
- **Frames.** CSV and BUFR read a frame from their in-memory rows, stopping
  at each station's latest value; a frame that would read more than
  2 000 000 rows answers an error naming `max_age`. Frames are cached
  (`[memory.caches] station_frame`, default 32 MiB, shared by all station
  collections; `station_frame_cache_*` in `/metrics`).
- **Revisions.** A CSV file is static until a reload. A BUFR store revises
  in place as reports arrive late or are corrected, so its layers' content
  version moves with the store, within about 10 s, and responses to an
  explicit `TIME` revalidate instead of being `immutable`. PostGIS: see
  [its README](crates/engine-postgis/README.md#station-map-layers).

### Station grid

A derived collection (`engine_type = "station-grid"`, #1082) that turns one
time slice of a station collection into a field: every station's value of a
parameter at an analysis time is interpolated onto a regular CRS84 grid, on
the fly, and served as one WMS/Maps/Tiles layer per parameter and through
EDR. With `features` in its `apis`, each station's leave-one-out residual is
a Features collection (#1206). The source is a CSV, BUFR or PostGIS stations
collection in the same config, whatever APIs it lists.

```toml
# collections.d/weather-analysis.toml
id = "weather-analysis"
title = "Finnish Weather Analysis (gridded stations)"
description = "Hourly temperature and wind speed fields."
engine_type = "station-grid"
apis = ["wms", "maps", "tiles", "edr", "features"]   # features: leave-one-out residuals

[station_grid]
source = "weather"                          # a csv, bufr or postgis stations collection
parameters = ["temperature", "wind_speed"]  # the source's names, one layer each
grid = { crs = "EPSG:4326", bbox = [19.0, 59.0, 32.0, 71.0], resolution = 0.05 }
method = "adw"              # "idw" (default) | "adw" | "nearest"
# power = 2                 # idw: d^-power (default 2); adw: decay exponent (default 4)
# correlation_length_km = 150   # adw only (default search_radius_km)
max_neighbours = 8          # default 8, at most 64
search_radius_km = 150      # default 150; a cell with no station in reach is nodata
max_age = "PT1H"            # a station's latest value not after the time, at most this old
cadence = "PT1H"            # analysis times; optional over csv and bufr (see below)
precompute = 3              # latest times computed ahead and re-checked, per parameter
poll_interval_secs = 60
# Corrections (#1206): raster collections of the same config, named by id.
# parameters = [{ name = "temperature", lapse_rate = -6.5 }, { name = "wind_speed", land_mask = false }]
# elevation_source = "terrain"      # heights in m, km, ft or gpm, or geopotential in m2 s-2
# land_mask_source = "land"         # a fraction (1) or a percentage (%)
# exclude_where = { exclude_from_gridding = true }   # station properties
```

- **Methods.** IDW is Shepard's inverse-distance weighting; ADW weights
  `exp(-d / correlation_length)^power`, times Shepard's angular term, so a
  cluster of stations counts less than its station count against a lone
  station in another direction; `nearest` is for categorical fields. All use
  great-circle distances (a 3-D neighbour search on the sphere), so stations
  either side of ±180° and around the poles neighbour each other. A cell
  centred on a station is that station's value.
- **Grid.** CRS84, `west > east` crosses the antimeridian, `[-180, …, 180,
  …]` goes round the Earth; at most 16 777 216 cells. Interpolation runs once
  per grid, never per output pixel: maps sample the grid nearest-cell through
  the output CRS like any raster.
- **Time.** The analysis times are every `cadence` (aligned to 00:00 UTC)
  across the source's temporal extent, the latest 10 000. Without `cadence`
  they are the source's own observation instants: every distinct time a CSV
  file or a BUFR store holds, off-hour reports included, a BUFR store's at
  most 10 s behind it. The source's own metadata does not list them. A
  PostGIS source lists none, so there the collection fails at load asking
  for a `cadence`. Over a live BUFR feed with ship or off-hour reports, a
  `cadence` keeps the axis regular. A map snaps to the latest analysis time
  not after its `TIME`/`datetime`.
- **Revisions.** Observations arrive late and are corrected. Every analysis
  fingerprints its input; a different input for a time already analysed
  moves that time's revision, which re-keys its grid, and the collection's
  content version, which re-keys the map caches; explicit-`TIME` responses
  revalidate (`max-age=60, must-revalidate`)
  rather than being `immutable`. The poll re-reads the latest `precompute`
  times of every parameter each cycle, so late reports for them show within
  one poll interval. It also re-reads up to 8 older times a cycle whose grid
  is still cached, newest first and round-robin, so with K such grids a
  late report shows within ⌈K / 8⌉ poll intervals: 6 for a day of hourly
  grids of two parameters at the default `precompute`. An older time whose
  grid is not cached is read from the source when it is next asked for; no
  request reads the source to look for a revision.
- **Input values.** A station's latest finite value not after the analysis
  time and at most `max_age` old; a null is no value. A PostGIS source turns
  the values its parameters' `valid_range` and `missing_values` reject into
  nulls (see [PostGIS observation data](#postgis-observation-data)), so a
  missing-value code such as `-32766` never reaches an analysis.
- **EDR.** `position`, `area`, `radius` and `cube` sample the cached grid
  the maps draw, at the cell under each point: a position query and WMS
  GetFeatureInfo answer the value the map shows, not an estimate at the exact
  point. Without `datetime` a query reads the latest analysis; an instant
  must be an analysis time (else 404); an interval reads every analysis time
  in it, at most 96 analyses (times × parameters) per query (else 400).
- **Caching and admission.** One grid per (collection, parameter, analysis
  time, revision of its input) in `[memory.caches] station_grid`, computed once for
  concurrent requests, on a pool of `MC_STATION_GRID_WORKERS` threads, with
  its bytes reserved against `[memory.caches] station_grid_compute`. A miss that is not
  ready by the request's deadline is a 503 with `Retry-After`, never a
  partial grid; its computation goes on and serves the retry.
- **Leave-one-out residuals (Features).** With each grid, the engine
  estimates every station of the slice from the other stations, by the
  same method, neighbours and radius, and keeps the residual (estimate
  minus value) with the cached grid. `/collections/<id>/items` serves one
  Point per station, parameter and analysis time, with `parameter`,
  `time`, `value`, `estimate`, `residual` (null with no other station in
  reach) and `neighbours`. A large residual is a station its neighbours do
  not support: a faulty sensor, a wrong position, or a local effect the
  network is too sparse for. `sortby=-residual` and `sortby=residual` list
  them first. `datetime` selects analysis times (the latest without one),
  at most 96 analyses (times × parameters) per request, else 400.
  `/items` never waits for a computation: an analysis not computed yet is a
  503 with `Retry-After: 1`, and the retry is served from the cache; the
  latest `precompute` times are kept ready.
- **Metadata.** Every API's collection description ends with the
  provenance: the source, parameters, method and grid. `/metrics` reports
  `station_grid_stations{collection,parameter}`, the stations behind the
  latest analysis, `station_grid_loo_rmse{collection,parameter}`, the RMSE
  of its leave-one-out residuals in the parameter's units, and
  `station_grid_loo_residuals{collection,parameter}`, the stations with
  one, plus `station_grid_analyses_total`, `station_grid_failures_total`,
  `station_grid_last_analysis_ms`, the `station_grid_cache_*` family and
  `station_grid_compute_*` admission.
- **Corrections.** `elevation_source` and `land_mask_source` name raster
  collections of the same config (GeoTIFF/COG, Zarr, NetCDF, GRIB, …),
  sampled once per engine onto the analysis cell centres by the poll; until
  they are, the collection has no analysis time (empty maps, EDR 404), never
  an uncorrected or unmasked one. A corrected parameter's station values are
  reduced to sea level with a lapse rate Γ (K/km), interpolated, and each
  cell gets Γ times its terrain height back. Γ is the parameter's
  `lapse_rate`, or −6.5 only where the source's own metadata says it is air
  temperature (BUFR's built-in `air_temperature`, a PostGIS
  `observed_property = "air_temperature"`), never from a name; a station's
  height is the one its source states (`elevation`), else the terrain at
  it. Cells outside the mask are nodata in maps and EDR alike, unless a
  parameter sets `land_mask = false`. `exclude_where` leaves out stations
  by their properties in the source's station inventory. A corrected
  parameter's residual is estimated from the other stations' sea-level
  values and put back at the station's own height; excluded stations and
  stations without a height have none, and the mask removes none. See
  [engine-station-grid](crates/engine-station-grid/README.md#corrections)
  and the disabled example `collections.d/weather-analysis-terrain.toml.disabled`.
- **Not yet:** quality-flag filters and projected analysis grids.

### Period products

A derived collection (`engine_type = "period"`, #1379) of statistics over
rolling windows of a gridded observation collection's frames: how much
rain fell in the last hour, three hours or day, without a client fetching
and summing every 5-minute radar frame.

```toml
[[collections]]
id = "radar-rain"
engine_type = "period"
apis = ["wms", "maps", "tiles", "edr"]

[collections.period]
source = "radar"                     # radar GeoTIFF, satellite or a station grid
statistic = "sum"                    # sum | mean | count_above
windows = ["PT1H", "PT3H", "PT24H"]  # one parameter per window
rain_rate = { a = 200.0, b = 1.6 }   # dBZ to mm/h, Z = a·R^b (Marshall–Palmer)
min_coverage = 0.9
```

- Each window ends at the source's latest frame and holds the frames before
  it; a frame counts for its spacing to the next, at most the source's
  cadence. With `rain_rate`, reflectivity becomes rain rate (below
  `min_dbz`, 7 dBZ by default, no rain) and `sum` is the accumulation in mm,
  `precipitation_amount_PT1H`, on the precipitation palette.
- A window below `min_coverage` serves nothing; `coverage_<window>` serves
  the share its frames cover. Each window has its own time axis: its end at
  the source's latest frame, and only that. Earlier ends are not kept, so
  accumulations cannot be animated or asked for at an earlier frame.
- The grid is a CRS84 grid with the source's cell counts while they fit
  `max_pixels` (default 40 000 000, at most 64 000 000): a 36 M-cell
  composite keeps them, at 218 MB per window. For a CRS84 source that is
  its native grid; a projected one (TM35FIN, LAEA) is resampled onto it.
  Past `max_pixels` the grid is halved and frames are read as the source
  renders that size (a GeoTIFF's overview). The load logs the grid and its
  bytes; [engine-period](crates/engine-period/README.md#memory-and-io) has
  the sizing table.
- Not over ODIM composites, which serve undetect (no echo) as nodata: a dry
  cell would be null instead of 0 mm. A frame that fails to read is
  retried at the next poll; one revised in place is never subtracted with
  its new values. Any edit to the source collection's config rebuilds the
  period collection.
- One `f32` + `u16` grid per window (6 bytes a cell), kept up to date as
  frames arrive: the leaving frame is read from the source again and
  subtracted; every window is re-summed from scratch after four lengths.
  Frames are read in strips of whole rows, at most `read_strip_cells` cells
  (default 4 Mi), each folded in and dropped, so a poll holds about 84 MB
  of frame values whatever the grid's size or the source's value type. A
  late frame inside a window moves its content version. The source must
  keep the longest window plus one frame.
- See [engine-period](crates/engine-period/README.md); the runnable example
  is `collections.d/radar-no-rain-accumulation-local.toml`.
- **Not yet:** past window ends computed on demand, `max` and `min`,
  forecast windows over a run's valid times, clock-aligned windows.

## OGC 3D Tiles

Volumetric weather data served as OGC 3D Tiles 1.1. Currently only the `odim-volume` (polar volume) engine implements `VolumeEngine`. Add `"3dtiles"` to a collection's `apis` to enable it.

### Representations

Each per-site PVOL collection exposes four product representations selectable at request time:

| `?representation=` | Content | Endpoint |
|--------------------|---------|----------|
| `points` (default) | `.pnts` point cloud — one point per radar echo cell, placed at its true ECEF position via the 4/3-Earth beam model | `content.pnts` |
| `isosurface` | glTF `.glb` isosurface mesh (marching tetrahedra) — a constant-value shell such as the 20 dBZ surface, with nested translucent shells supported via `?threshold=20,35,50` | `content.glb` |
| `echotop` | glTF `.glb` echo-top column mesh — extruded bins from ground up to the highest echo ≥ threshold, notches between higher columns filled, height-coloured | `content.glb` |
| `voxels` | glTF `.glb` cylindrical voxel grid (`EXT_primitive_voxels` draft extension, CesiumJS ≥ 1.142 only) | `voxel/tileset.json` + content |

The two mesh representations require the glTF extension `KHR_mesh_quantization` (16-bit positions, 8-bit normals), which CesiumJS supports.

### Time-Dynamic Playback

Each tileset includes a `times` manifest of all available volume timestamps (RFC 3339 `…Z`, sorted ascending). The bundled CesiumJS viewer preloads one tileset per timestamp and animates by toggling visibility — scrubbing and playback require no additional network requests per frame.

### Routes and Query Parameters

| Route | Key parameters |
|-------|----------------|
| `GET /3dtiles/collections/{id}/tileset.json` | `representation`, `quantity`, `datetime`, `min_value`, `threshold` (comma list ≤5, isosurface only), `resolution` (`low`/`med`/`high`) |
| `GET /3dtiles/collections/{id}/content.pnts` | `quantity`, `datetime`, `min_value` |
| `GET /3dtiles/collections/{id}/content.glb` | `representation`, `quantity`, `datetime`, `threshold`, `resolution` |
| `GET /3dtiles/collections/{id}/voxel/tileset.json` | `quantity`, `datetime`, `resolution` |
| `GET /3dtiles/`, `GET /3dtiles/collections` | `f`: `json` or `application/json` only; any other value, `html` included, is a 400 naming the supported format |
| `GET /3dtiles/viewer` | Built-in CesiumJS SPA; `?base=` selects another API path on the same origin (e.g. a proxy prefix); `collection`, `quantity`, `representation`, `min_value`/`threshold`, `resolution` and `datetime` open a view, and the page keeps them in the URL as the view changes |

`datetime` accepts any RFC 3339 instant and selects the nearest available volume; omitting it selects the latest. `?datetime=` values that exactly match an advertised volume time receive `Cache-Control: max-age=86400, immutable`; others receive `max-age=60`.

### Quantities and the viewer

Each quantity is drawn with the default style of its WMS/Maps/Tiles parameter layer: the collection's `[[wms.parameters]]` entry, a style bundle, the built-in parameter defaults, then its `[wms]` fields, so a moment reads the same in 2D and 3D. Radial velocity has a built-in default, a diverging ramp in m/s. A correlation coefficient reads over 0–1 where a `[[wms.parameters]]` entry sets that range, as the shipped PVOL example configs do; a moment nothing styles takes the collection's `[wms]` palette. The point cloud and isosurface shells are painted with that ramp, and each `quantities[]` entry of `GET /3dtiles/collections/{id}` carries its `unit`, a `legend` (`title`, `unit`, `min`, `max` and sampled `#rrggbb` `stops`) and a suggested `min_value` floor: 5 for dBZ, `null` for every other quantity. `GET /3dtiles/collections` lists the same entries without their legends. The top-level `legend` is the default quantity's. The viewer relabels its filter with the quantity's unit and offers the isosurface, echo-top and voxel views for reflectivity only, since the server seals those grids at the −32 dBZ no-echo floor whatever the quantity.

The viewer page runs under a Content-Security-Policy that allows scripts from the server and the pinned CesiumJS release on cesium.com only. The page's script loads CesiumJS without blocking the page. When CesiumJS fails to load, has not arrived after 12 seconds, or WebGL is off, the page still lists every collection with links to its 3D Tiles document and its collection page in the other APIs; a CesiumJS that arrives late still starts the 3D view.

### Config

```toml
[[collections]]
id = "radar-fi-volume"
title = "FMI radar polar volumes"
engine_type = "odim-volume"
apis = ["edr", "wms", "maps", "tiles", "3dtiles"]
data_path = "testdata/radar-fmi-pvol"

[collections.odim]
poll_interval_secs = 300
# max_files = 48    # retain last 48 volumes for time-dynamic playback
```

### Caching

Two complementary LRU caches reduce per-request compute:

- **Content cache** (`[memory.caches] tiles3d_content`, default 512 MB) — caches encoded `.pnts`/`.glb` bytes keyed by (collection, product, quantity, datetime, params, dims, colour-ramp fingerprint) plus a data-version hash derived from `VolumeInfo.times`. Concurrent identical requests share one compute via single-flight coalescing.
- **Voxel-grid cache** (`[memory.caches] pvol_voxel_grid`, default 512 MB, engine-side) — caches the polar-resampled `VoxelGrid` (keyed by file + quantity + dims) so isosurface, echo-top, and voxels all share one resample pass. Threshold changes re-use the cached grid.

Cache metrics: `tiles3d_content_cache_*` and `pvol_voxel_grid_cache_*` in `/metrics`.

### PostGIS observation data

```toml
[[collections]]
id = "fmi-obs"
title = "FMI Weather Observations"
description = "Per-parameter hypertables on TimescaleDB"
engine_type = "postgis"
apis = ["edr", "features"]

[collections.postgis]
dsn_env = "FMI_OBS_DSN"             # env-var name holding the postgres:// URL

[collections.postgis.stations]
table = "public.stations"
id_col = "wigos_id"
label_col = "name"
geom_col = "the_geom"
property_cols = ["territory"]

[collections.postgis.observations]
shape = "per_parameter"             # "long" | "wide" | "per_parameter"
station_fk_col = "wigos_id"
time_col = "time"
time_col_tz = "UTC"                 # required when time_col is timestamp w/o tz
value_col = "value"

[[collections.postgis.observations.tables]]
parameter = "air_temperature"
table = "public.airtemperature"

[[collections.postgis.parameters]]
name = "air_temperature"
label = "2 m air temperature"
unit = "degC"
observed_property = "air_temperature"
valid_range = [-80.0, 60.0]         # optional, inclusive: values outside are null
missing_values = [-32766]           # optional, ≤ 16 sentinels stored instead of NULL
```

- Requires PostgreSQL ≥ 13, PostGIS ≥ 3.0; TimescaleDB optional but recommended.
- A value outside a parameter's `valid_range` or equal to one of its `missing_values` is served as null, like a NULL ([#1210](https://github.com/mrauhala/meteocore/issues/1210)): EDR series keep its time, and the station map layers and a `station-grid` collection over the source use each station's latest valid value.
- TLS follows the DSN's `sslmode`: `verify-full` with an optional `sslrootcert` for a database on another host; the default `prefer` encrypts when the server offers it and verifies nothing.
- Add `wms` or `maps` to `apis`, or a `[collections.postgis.map]` section, for one map layer per parameter, each station a marker coloured by its latest value within `max_age` (default `PT1H`), on `time_step` frames (default `PT10M`), the most extreme value on top (see [Station symbol layers](#station-symbol-layers)). With either, `tiles` serves them as raster tiles beside the vector tiles.
- Full reference lives in `crates/engine-postgis/README.md` (role SQL, index recipes, station map layers, startup hard-error vs. WARN list).

## OGC API - Features

### Query Parameters

| Parameter | Format | Description |
|-----------|--------|-------------|
| `bbox` | `west,south,east,north` or 6-value 3D | Bounding box filter. Supports antimeridian-crossing. |
| `limit` | integer | Page size. Default 100, max 1000. |
| `offset` | integer | Pagination offset. Default 0. |
| `datetime` | RFC 3339 instant or interval | Temporal filter. Supports open bounds (`../end`, `start/..`, or `/end`, `start/`). |

### Response Details

- Content-Type: `application/geo+json`
- FeatureCollection responses include `timeStamp`, `numberMatched`, `numberReturned`
- Collection metadata includes `extent.spatial.bbox`, `crs`, `storageCrs`

## WMS 1.3.0

A single `/wms/` endpoint dispatches on the `REQUEST` query parameter:

- **GetCapabilities** — XML capabilities listing layers, CRS, extents, time dimension, and styles. Its `<Service>` advertises the GetMap limits as `<LayerLimit>5</LayerLimit>`, `<MaxWidth>8000</MaxWidth>` and `<MaxHeight>8000</MaxHeight>`, so a client can size its requests.
- **GetMap** — render a map image as PNG, JPEG, or WebP, of up to five layers drawn over each other in list order (see [Several layers](crates/api-wms/README.md#several-layers))
- **GetFeatureInfo** — what each queried layer shows at a pixel of the map, as `text/plain`, `application/json` (GeoJSON) or `text/html`, at the time, run and level GetMap draws: a layer's value is the collection's EDR position query at the pixel's centre, whether or not the collection lists `edr`; an RGB composite answers each band's value at the scan it is drawn from; CAP alerts, the ODIM `CELLS` overlay and PostGIS lightning answer the features the map draws there (the active alerts whose areas hold the point, the tracked cell whose outline does, the strikes whose drawn disc covers the pixel), at most `FEATURE_COUNT` (default 1, at most 50) with the total stated. Station symbol (CSV, BUFR, PostGIS) and nowcast layers are not queryable. It waits in the render queue under its own 10 s deadline, `MC_FEATURE_INFO_TIMEOUT_MS`. See [GetFeatureInfo](crates/api-wms/README.md#getfeatureinfo)
- **GetLegendGraphic** — render a colormap legend strip

WMS, OGC API - Maps, and OGC API - Tiles share the same `MapEngine`, render semaphore, rendered-image cache, and colormaps. Only the HTTP layer is WMS-specific.

### Layer Names

A layer name is either:

- `{collection-id}` — for single-parameter engines (e.g. GeoTIFF)
- `{collection-id}/{parameter}` — for multi-parameter engines (GRIB, multi-param QueryData)
- `{collection-id}/{composite}` — an RGB composite of a satellite collection (see [RGB composites](#rgb-composites))

For multi-parameter engines, GetCapabilities emits a parent layer with no `<Name>` wrapping one child layer per parameter, then one per RGB composite. A composite's child layer carries its own `time` dimension, the scans every band it reads has, an `<Abstract>` naming what each channel reads, and a single `default` style whose LegendURL is the channel list. `LAYERS=ecmwf-ifs/2t` requests the `2t` parameter. The parent is not advertised, but `LAYERS=ecmwf-ifs` is accepted: it draws the default parameter with that parameter's own style, the image and legend `ecmwf-ifs/<default parameter>` gives (#1133). A parameter that the engine doesn't advertise returns `LayerNotDefined` (rather than silently falling back to the default), so callers can't cache a wrong-parameter image under a typo.

### GetMap Parameters

| Parameter | Required | Description |
|-----------|----------|-------------|
| `SERVICE` | yes | Must be `WMS` |
| `VERSION` | yes | Must be `1.3.0` |
| `REQUEST` | yes | `GetMap` |
| `LAYERS` | yes | Up to five comma-separated layer names (see [Layer Names](#layer-names)), drawn in list order, the first at the bottom. `TIME`, `ELEVATION` and `DIM_REFERENCE_TIME` apply to the layers that have that dimension |
| `CRS` | yes | `CRS:84`, `EPSG:4326`, `EPSG:3857`, `EPSG:3067`, or `EPSG:3035` |
| `BBOX` | yes | Bounding box — axis order depends on CRS (see below) |
| `WIDTH` | yes | Image width in pixels (max 8000) |
| `HEIGHT` | yes | Image height in pixels (max 8000) |
| `FORMAT` | no | `image/png` (the default when absent), `image/jpeg`, or `image/webp`; see [Choosing an image format](#choosing-an-image-format) |
| `STYLES` | no | One style name per layer, by position (empty or missing = `default`; `STYLES=a,,b`) |
| `TIME` | no | ISO 8601 timestamp, or a reduced one such as `2026-03-24T23Z` read as the start of its period; defaults to the latest available |
| `DIM_REFERENCE_TIME` | no | Model run, on forecast layers: one of the layer's `reference_time` values, drawn exactly. Without it the server picks the newest run that has the layer at `TIME`. GetCapabilities lists for each layer the runs that have it, and its default is the run the default `TIME` is drawn from: an older one while the newest run is still arriving or ends earlier |
| `TRANSPARENT` | no | `FALSE` (default, as WMS 1.3.0 specifies) returns an opaque image with nodata painted in `BGCOLOR`; `TRUE` keeps nodata transparent. Send `TRUE` for a layer overlaid on others; OpenLayers' WMS sources do unless told otherwise. With several layers it applies once, to the image they make together |
| `BGCOLOR` | no | `0xRRGGBB` background for `TRANSPARENT=FALSE` and JPEG output; default `0xFFFFFF` (white) |
| `QUALITY` | no | Vendor parameter: encoder quality, an integer from 1 to 100, for `image/webp` and `image/jpeg`. WebP 1–99 is lossy at that quality, 100 lossless; without it WebP uses the collection's `[wms] webp_quality`, else lossless. JPEG defaults to 85. With `image/png`, or out of range, it is `InvalidParameterValue` (400). GetMap only: GetLegendGraphic ignores it and stays lossless. |

### Choosing an image format

The server encodes the format the request names, WMS `FORMAT` or Maps and Tiles `f`, and PNG when it names none; it never picks a format on its own. PNG is lossless, and an image of at most 256 colours, such as radar or another palette of discrete classes, is an 8-bit indexed PNG. A continuous palette (temperature, pressure, precipitation, wind, cloud cover: colours interpolated between stops) draws more than 256 colours in almost any view, so its PNG falls back to 32-bit RGBA and is large. Request continuous layers, NWP fields above all, as lossy WebP at a quality around 80:

- WMS `FORMAT=image/webp&QUALITY=80`; Maps and Tiles `f=image/webp&quality=80`. A collection's `[wms] webp_quality = 80` sets that quality for every WebP request to it that names none, in all three APIs; the shipped GRIB, NetCDF and Zarr NWP examples set it. PNG and JPEG requests are unaffected.
- In a production deployment, 1024 × 1024 temperature GetMaps were 650–920 KB as PNG and 18–42 KB as WebP at quality 80, 20–36 times smaller, for 3–4 ms more encoding. Precipitation frames with rain in view were 4–8 times smaller. A 24-frame animation drops from about 20 MB to under 1 MB, and on most client links the transfer, not the render, sets the frame rate: at 20 Mbit/s one PNG frame takes about 300 ms to arrive.
- The committed GFS 2 m temperature fixture (`testdata/grib-gfs-complex`, 1°), drawn with the `noaa-gfs` example's style at 1024 × 1024 over Europe in EPSG:3857, is 792 KB as PNG, 343 KB as lossless WebP and 22 KB as WebP at quality 80.
- Keep radar and other discrete-class palettes lossless: PNG, or WebP at quality 100, which is also WebP's default when the collection sets no `webp_quality`. Lossy coding blurs class edges and shifts pixels off the palette.

Lossy WebP keeps its alpha plane lossless, so `TRANSPARENT=TRUE` nodata stays exactly transparent. The rendered-image cache and the ETag key on the quality actually used, so a lossy and a lossless image of one view are never mixed up.

### WMS 1.3.0 BBOX Axis Order

WMS 1.3.0 axis order is CRS-dependent:

| CRS | Axis order | Example for the same area |
|-----|------------|---------------------------|
| `CRS:84` | lon/lat | `BBOX=10,55,30,70` |
| `EPSG:4326` | **lat/lon — swapped!** | `BBOX=55,10,70,30` |
| `EPSG:3857` | easting/northing (meters) | `BBOX=1113194,7361866,3339584,11271098` |
| `EPSG:3067`, `EPSG:3035` | easting/northing (meters) | — |

Internally the handler normalizes everything to WGS84 `[west, south, east, north]`. Test with both `CRS:84` and `EPSG:4326` if you maintain a client — getting this wrong silently rotates the image.

### GetLegendGraphic Parameters

| Parameter | Required | Default | Description |
|-----------|----------|---------|-------------|
| `LAYER` (or `LAYERS`) | yes | — | A layer name, `{id}` or `{id}/{param}`. The legend resolves its style as GetMap does: a `{id}/{param}` layer uses that parameter's style, and the `{id}` of a multi-parameter collection its default parameter's |
| `STYLES` | no | `default` | Style name. Note: only the plural form works on this endpoint, unlike GetMap which accepts both. Tracked in #165. |
| `WIDTH` | no | `40` | Pixels, capped at 256 |
| `HEIGHT` | no | `200` | Pixels, capped at 1024 |
| `FORMAT` | no | `image/png` | `image/png`, `image/jpeg`, or `image/webp`. Any other value returns `InvalidFormat`. |

Legends are static — they always carry `Cache-Control: public, max-age=86400, immutable`.

An RGB composite layer has no colour bar: its legend (`STYLE=default`, the only one) lists the red, green and blue channels, each with what it reads, its range, gamma and the bands' unit. `FORMAT=application/json` returns the same list as `{style, parameter, title, channels: [{channel, label, parameters, min, max, gamma, unit}]}`.

### Errors

Errors are returned as `ServiceExceptionReport` XML with WMS 1.3.0 error codes: `LayerNotDefined`, `StyleNotDefined`, `InvalidCRS`, `InvalidDimensionValue`, `MissingParameterValue`, `InvalidFormat`, `InvalidParameterValue`, `OperationNotSupported`. A `LAYERS` list naming an undefined layer or style answers `LayerNotDefined` / `StyleNotDefined` before the one-layer limit refuses the list. HTTP status is 400 for client errors, 503 when the render semaphore is saturated (`Server busy, try again later`), and 500 for internal errors (the message is redacted in the response body; the original detail is captured via `tracing::warn!` for operators).

### Rendering Pipeline

1. Parse and validate WMS parameters; normalize BBOX to WGS84 `[west, south, east, north]`.
2. Resolve `MapEngine` by collection ID. For `{id}/{param}` layers, validate `{param}` against `RasterInfo::parameters`.
3. Build a cache key from quantized bbox, layer, style, format, CRS, width, height, time, and parameter.
4. Check the rendered-image cache (shared LRU). On hit: compare the cached entry's content-derived ETag against `If-None-Match` — match → `304` with `X-Cache: HIT`, otherwise return the cached bytes with `X-Cache: HIT`.
5. On miss: acquire a render semaphore permit (timed out → 503). Run `MapEngine::get_raster_tile()` on a blocking thread — the engine projects the bbox into the source CRS, picks the best overview, reads source tiles, and resamples (nearest-neighbor).
6. Empty (all-nodata) tile: serve the empty image in the requested format and quality: `BGCOLOR`, white by default, or transparent with `TRANSPARENT=TRUE` in PNG or WebP. Error: serve the red error tile (WMS only) in the requested format too, flattened onto the background unless `TRANSPARENT=TRUE` keeps its alpha in PNG or WebP. Each is encoded once per size, background and format, on the blocking thread of step 5, and kept in a byte-bounded memo. Neither is inserted into the rendered-image cache.
7. Populated tile: colorize (LUT for discrete data, linear gradient for continuous), encode to PNG/JPEG/WebP, wrap in `CachedRendered` (which derives the ETag via FNV-1a over the bytes), and insert into the cache.
8. Compare the freshly-computed ETag against `If-None-Match` — match → `304` carrying the same `X-Cache` label the 200 would have (`MISS`, `EMPTY`, or `ERROR`), otherwise return the body with `X-Cache: MISS | EMPTY | ERROR`. Revalidations stay categorised the same as initial fetches on dashboards.

An RGB composite layer takes the same pipeline with two differences. The time is resolved once for all its bands, as the latest scan they share at or before `TIME`, and that scan keys the caches and is the one every band is read from. The engine returns all bands in one `get_raster_tiles` call, and `ds_render` composes them by the channels instead of colorizing. Bands that share no scan render the empty image without reading anything. `TRANSPARENT`/`BGCOLOR` apply as for a parameter layer, and EPSG:3857/3067/3035 go through meta-tiling, which caches the composed tiles.

### Styling (shared with Maps and Tiles)

Styles live under each collection's `[wms]` block — Maps and Tiles read the same configuration via the shared `MapEngine`/`StyleInfo` registry, so a style defined here is available to all three APIs.

**Built-in colormaps:**

| Name | Description | Default range |
|------|-------------|---------------|
| `radar_dbz` | Standard radar reflectivity ramp | 0–70 dBZ |
| `radar_smhi` | SMHI radar reflectivity ramp (gray below-threshold) | -30–70 dBZ |
| `radar_fmi` | FMI summer radar reflectivity ramp | -32–58 dBZ |
| `radar_bookbinder` | Bookbinder 8-bit Z curve | -32–94.5 dBZ |
| `radial_velocity` | Doppler radial velocity, diverging blue → white → red | ±48 m/s |
| `grayscale` | Linear black → white | 0–1 |
| `viridis` | Perceptually uniform (good default) | 0–1 |
| `temperature` | One scale for every level: ink → purple → blue → ice white, a hard edge at 0 °C to green → yellow → orange → red → wine | -90 to 50 °C |
| `temperature_classic` | The pre-widening `temperature`: purple → blue → cyan → green → yellow → red | -40 to 50 °C |
| `precipitation` | Transparent → blue → purple → white | 0–50 mm |
| `precipitation_accumulation` | `precipitation`'s colours at four times its values, for accumulations over a forecast run | 0–200 mm |
| `precipitation_rate` | Precipitation-rate ramp | 0–30 mm/h |
| `wind_speed` | Green → yellow → orange → red → purple | 0–50 m/s |
| `pressure` | Mean sea-level pressure, purple low → neutral → red high | 950–1050 hPa |
| `humidity` | Relative humidity, dry brown → pale → green → blue | 0–100 % |
| `humidity_fraction` | `humidity` for a fraction | 0–1 |
| `cloud_cover` | White overlay with increasing opacity | 0–100 % |
| `cloud_cover_fraction` | `cloud_cover` for a fraction | 0–1 |
| `cap_severity` | CAP alert severity codes, grey/green/yellow/orange/red | 0–4 |
| `lightning_age` | Lightning strike age, near-white → orange → dark violet | 0–60 min |
| `ir_bt_grey` | Satellite IR brightness temperature, cold white → warm black | 180–330 K |
| `ir_bt_enhanced` | IR grey with a colour ramp over cold cloud tops below 243 K | 180–330 K |
| `diverging` | Blue → white → red for signed fields, zero on the midpoint of a symmetric range | 0–1 |

**Style range vs palette values** (#823): `min` and `max` set the value range
a style renders. Normalized palettes (`viridis`, `grayscale`, `diverging`,
range 0–1) always span it. Every other palette keeps its physical values: a range that
overlaps its stops clips, so on `temperature` with `min = 0`, `max = 40`,
0 °C keeps its own colour. Only a range lying entirely outside the palette's
values is rescaled onto them, because clipping could then paint only one
colour. That is usually a unit mismatch, such as the °C `temperature`
palette given a kelvin range. Legends show the rescaled values; the
palette's title keeps its original unit. The same rule applies to inline
`color_stops`.

**Reversed palettes** (#872): `min` above `max` draws the palette reversed
over the range, as a composite channel's `min > max` inverts it. Viridis with
`min = 100`, `max = 0` puts yellow at 0 and purple at 100, and `temperature`
with `min = 40`, `max = 0` gives 0 °C the colour of 40 °C. The range is fitted
by the rule above as if given low to high, then reversed. A `.pal` display
threshold moves with its colour to the top of the range: values above it
vanish. Legends list the range low to high with the reversed colours.

**Per-parameter default styles** (#320) — parameters of multi-parameter
collections (GRIB, QueryData, Zarr, NetCDF, radar volumes) with no explicit style,
and the one parameter a single-parameter collection with no configured palette
draws, are matched against a built-in defaults table by normalized name/title plus
each parameter's unit: the lightning strike-age layer `lightning_age` (min) →
`lightning_age` over 0–60 min, temperature and dew point such as `t`/`t2m`/`2t`/`TMP`/`2d`
(unit K or C) → `temperature` over one range for every level, −90…50 °C or
183.15…323.15 K, so a colour means the same temperature from the surface to
the stratosphere,
`msl`/`mslp` (Pa or hPa) → `pressure`, `DBZH`/`dbz` → `radar_dbz`,
`VRADH` → `radial_velocity`, satellite brightness temperature / cloud top
temperature (unit K) → `ir_bt_enhanced`, relative humidity/cloud/wind
speed/precipitation likewise; a precipitation rate in mm/h (the engines
that convert units serve a kg m⁻² s⁻¹ rate in mm/h) → `precipitation_rate`
over 0–30 mm/h. Relative humidity and cloud cover in `%` take `humidity`
and `cloud_cover` over 0–100; NetCDF and Zarr serve CF fractions in `%` where
the `standard_name` says so (`relative_humidity`, any `…_area_fraction` or `…_area_fraction_in_atmosphere_layer`, such
as MEPS `relative_humidity_2m` and `cloud_area_fraction`). In unit `1`, as a
source serves a fraction unconverted, they take the fraction twins
`humidity_fraction` and `cloud_cover_fraction` over 0–1, since the percent
palettes would clip a 0–1 range to their bottom 1 %; the CF area fractions
`cloud_area_fraction`, its `low_`/`medium_`/`high_type_` layers and
`fog_area_fraction` take them in unit `1` and the percent palettes in `%`;
without a known unit their names select nothing, though a title naming
cloud cover takes the cover rule's percent fallback, as any cloud-cover
title does. Precipitation accumulated from a run's start
(`precipitation_amount_acc`, and `rainfall_`, `snowfall_` and
`graupelfall_amount_acc`; kg m⁻² or mm) takes `precipitation_accumulation`
over 0–200 mm; the per-step amounts NetCDF derives from them
(`precipitation_amount` and the rest, in mm) take the per-step
`precipitation` over 0–50 mm. Signed fields take
`diverging` centred on zero: `u`/`v`/`10u`/`10v` wind components and the
grid-relative `x_wind`/`y_wind`/`x_wind_10m`/`y_wind_10m` (±40 m/s,
±80 kt), MEPS's pressure-level `x_wind_pl`/`y_wind_pl` (±80 m/s, ±160 kt:
one range serves every level, and the jet at 300–250 hPa reaches 60–80 m/s;
their derived `wind_speed_pl` takes `wind_speed` over 0–80 m/s), vertical
velocity `w` (±2 Pa/s; geometric ±1 m/s), vorticity `vo` (±2·10⁻⁴ s⁻¹) and
divergence `d` (±1·10⁻⁴ s⁻¹). `viridis` covers geopotential height
`gh`/`HGT`/`geopotential_height_pl` (0–21 000 gpm, every pressure level up
to 50 hPa) and geopotential `z`/`GP`/`geopotential_pl` (the same heights
× g₀, 0–205 940 m² s⁻²), surface pressure `sp`
(500–1050 hPa, apart from MSLP), specific humidity `q` (0–0.02 kg/kg or
0–20 g/kg, never the relative-humidity percent range) and total column
water vapour `tcwv` (0–70 mm); snowfall `sf` (mm) takes `precipitation`.
Unit-gated rules never guess (a temperature with no unit hint stays on the
collection style). Units match in any spelling, here and in
`[[parameter_defaults.unit_ranges]]`: `kg/m^2`, `kg m**-2` and `kg m-2`
are one unit, as are `m/s` and `m s-1`, or `degC` and `°C`. On a
multi-parameter collection defaults win over the collection-level colormap
for those parameters; on a single-parameter collection the `[wms]` or bundle
default palette wins, whether or not a request names the parameter. Opt out per
collection with
`[wms] parameter_defaults = false`, or add/override rules globally with
top-level `[[parameter_defaults]]` blocks (`names`/`contains`, `colormap`,
`min`/`max` or `[[parameter_defaults.unit_ranges]]`). A request naming no
parameter, a WMS `LAYERS=<collection>` or a Maps or Tiles request without
`parameter-name`, draws the default parameter with that parameter's style
too (#1133).

For multi-parameter rasters, defaults and legend labels use each selected
parameter's own unit: GRIB, NetCDF and Zarr display units, QueryData FMI
parameter-number units, or ODIM quantity units.
Temperature, pressure and the signed, geopotential, specific-humidity,
column-water, snowfall, run-start accumulation and CF area-fraction defaults
above require a known unit; unknown units (including a QueryData parameter
number without a sourced unit) stay unlabelled and use the configured
fallback style. Explicit parameter styles still take precedence.

**Contour lines** (#1378) — a style with a `contour` table draws lines at
every `base + k × interval` of the parameter, in its served unit:
isobars, isotherms, height contours. They are drawn into the image, so WMS
(meta-tiled or direct), Maps and Tiles draw the same lines, and a line
leaving one tile meets itself in the next: every render reads its field a
pixel or two past its edges. With a `colormap` (or `color_stops`) the lines
are drawn over that fill; without one they are drawn alone on a transparent
image, ready to lay over another layer (`LAYERS=gfs/2t,gfs/msl&STYLES=,contours`).
No labels yet.

```toml
[[collections.wms.styles]]
name = "isobars"              # required for lines alone
parameter = "msl"             # or parameters = ["msl", "prmsl"]
contour = { interval = 4.0, base = 0.0, color = "#000000", width = 1.0 }

[[collections.wms.styles]]
name = "isotherms_filled"
parameters = ["2t"]
colormap = "temperature"      # the fill under the lines; min/max set its range
contour = { interval = 2.0, color = "#b40000cc", width = 1.5 }
```

`interval` must be positive; `base` (default 0) is a value a line passes
through; `color` is `#RRGGBB` or `#RRGGBBAA` (default black); `width` is in
output pixels, anti-aliased, more than 0 and at most 8 (default 1). Bundle
extras (`[[style_bundles.extras]]`) take the same table. Every value is
checked at load. An unknown key in the `contour` table fails the load; one
in a style entry or bundle extra (`interval = 4` outside the table) loads
with a warning naming the collection, the style and the key. Where the source is two or more cells per output pixel, the field
is smoothed lightly before tracing so lines stay smooth; lines end where
the data does.

The built-in defaults also offer a style `contours` next to the default
fill, lines alone, on every parameter layer whose quantity has them (and on
the collection's own layer when it draws one parameter): `Isobars` every
4 hPa (400 Pa) on mean sea-level pressure, `Height contours` every 6 dam
(60 gpm, 6 dam, or 60 g₀ m² s⁻² on geopotential) and `Isotherms` every 2 K
in dark red, through 0 °C (base 273.15 in K). The default style is
unchanged. A configured style named `contours` replaces them; `[wms]
parameter_defaults = false` turns them off; station symbol layers never get
them. A `[[parameter_defaults]]` rule gives its own, unit-gated like its
ranges; one that restyles only the fill keeps the built-in lines, and
`contours = []` offers none:

```toml
[[parameter_defaults]]
names = ["msl"]
colormap = "pressure"
contour_title = "Isobars every 2 hPa"
[[parameter_defaults.contours]]
unit = "hPa"                  # any spelling, as unit_ranges
interval = 2.0
# base = 0.0; color = "#000000"; width = 1.0
```

GetCapabilities lists the style on its layer, and the Maps and Tiles style
lists name it after the collection's own styles with the `parameters` whose
layers offer it (their links carry `parameter-name`). Its legend is a line
swatch and the interval, `every 4 hPa` (`every 2 K through 273.15 K` when
the base is not a multiple of the interval), and the JSON legend carries a
`contour` member: `interval`, `base`, `color`, `width`, `fill` and that
`description`; lines alone have no `stops`. A style only some parameters
offer is listed with those `parameters`, and its links name the first
(`?parameter-name=`), so they resolve: the styled map tileset list and
tileset of the shared root take `parameter-name` for such a style.

WMS meta-tiles a contour view only when its resolution is a step of the
meta-tile ladder, as a client zooming in whole steps sends. Between steps
the tiles would be downsampled by up to √2, nearest, dropping line pixels,
so such a view renders directly: one engine read and one trace per view,
with only exact repeats served from the rendered-image cache. A field
whose interval puts more than four lines through one output cell draws
the lowest four there, a solid band anyway.

Measured on a 1024 × 1024 EPSG:3857 view of 16 uncached meta-tiles (`cargo
run --release -p ds-render --example contour_cost`, a synthetic field),
tracing and drawing the lines took 10 ms against 2 ms for colorizing the
fill alone, 12 ms over a fill and 19 ms with two smoothing passes; each tile
reads 258 × 258 pixels instead of 256 × 256. With every meta-tile cached the
view assembles in 3 ms; rendered directly, as off the ladder, it costs its
engine read every time (59 ms of the synthetic field) plus 8 ms to trace.

**Named custom colormaps** — define once, reference anywhere a built-in
name works (`[wms] colormap`, `[[wms.styles]]`, `[[wms.parameters]]`, style
bundles). Only in top-level `config.toml` (like `[[style_bundles]]`), or as
files in `colormaps_dir`:

```toml
[[colormaps]]
name = "radar_house"
title = "House Radar Style"
# interpolation = "step"      # "linear" (default) | "step" (discrete classes)
# nodata_color = "#00000000"  # optional
color_stops = [
  { value = 5.0,  color = "#414141" },
  { value = 60.0, color = "#FF0000" },
]
```

A user colormap may shadow a built-in name (replacing it server-wide; logged
as a warning). Duplicate user names and unknown `colormap = "..."`
references anywhere in config are load errors — a typo fails startup/reload
instead of silently rendering viridis.

**Custom color stops** override the built-in colormap:

```toml
[collections.wms]
[[collections.wms.color_stops]]
value = 0.0
color = "#00000000"
[[collections.wms.color_stops]]
value = 50.0
color = "#FF0000"
```

**Named styles** add alternatives next to `default`. `name` defaults to
the `colormap` reference and `title` to the referenced palette's title, so
a pure palette reference is a one-liner (`colormap = "x"`); set either
field to override:

```toml
[[collections.wms.styles]]
name = "grayscale"
title = "Grayscale"
colormap = "grayscale"
min = 0.0
max = 70.0
```

In a multi-parameter collection each parameter has its own layer, and an
untagged named style is offered on every one of them. Limit a style to
the layers it suits with `parameter` (one layer) or `parameters` (several;
not both). A style with a `parameters` list is not offered on the
collection's base layer, which has no single parameter to draw:

```toml
[[collections.wms.styles]]
name = "fmi-hires"
colormap = "fmi_hires_temperature"
min = -50.0
max = 50.0
parameters = ["t", "2t", "TMP", "temperature_2m"]   # names that don't exist are ignored
```

A collection that draws one parameter does not offer a style whose
`parameter` is another one, so a bundle shared by radar and wind
collections can carry both kinds. The names must match: a style with
`parameter = "DBZH"` is not offered on a collection whose parameter is
`reflectivity`; the load logs which styles were left out.

A named style with no `colormap`, `color_stops` or `contour` loads, but
logs a warning: it draws the generic `viridis` palette.

Style names are unique per collection, so the list is also how one style
reaches several layers. It works in `[[style_bundles.extras]]` too: one
shared bundle can list every model's temperature names, and each
collection attaching it gets the style on whichever of those layers it has.

Or attach a reusable `[[style_bundles]]` block defined in top-level `config.toml` via `style_bundle = "..."` — see the [Configuration](#configuration) section.

**`[wms]` config fields:**

| Field | Required | Default | Description |
|-------|----------|---------|-------------|
| `style_bundle` | no | — | Name of a shared `[[style_bundles]]` block. Merges with the inline fields below (bundles v2): inline wins slot-wise (palette source / min / max), per parameter; named styles union with inline winning name clashes. Bundles can carry shared `[[style_bundles.parameters]]` blocks. |
| `colormap` | no | `viridis` | Built-in colormap for the default style |
| `color_stops` | no | — | Array of `{value, color}` entries. Overrides `colormap` for the default style. |
| `min` | no | from colormap | Minimum value for the default style's range |
| `max` | no | from colormap | Maximum value for the default style's range |
| `styles` | no | — | Array of named styles |
| `parameters` | no | — | Per-parameter default-style overrides (multi-parameter engines) |
| `rendered_cache_mb` | no | — | Deprecated: set `[server] rendered_cache_mb` instead. The rendered-image cache is one server-wide cache; this key sizes it only while the `[server]` key is unset, and then the largest value among the WMS, Maps and Tiles collections wins. Either case logs a warning. |
| `webp_quality` | no | lossless | Default quality, 1–100, for this collection's `image/webp` maps and tiles in WMS, Maps and Tiles: 1–99 lossy, 100 lossless. A request's own `QUALITY` / `quality` wins, including 100 for lossless. Not applied to JPEG. Validated at load. Collection-level only; style bundles do not carry it. 80 suits continuous NWP layers: see [Choosing an image format](#choosing-an-image-format). |

### Limits

| Limit | Value |
|-------|-------|
| `MAX_MAP_PIXELS` (`WIDTH × HEIGHT`) | 64,000,000 |
| `MAX_MAP_DIMENSION` (`WIDTH` or `HEIGHT`) | 8,000 px |
| Render permits | `[server] render_concurrency`, default 2× CPU cores (minimum 8) |
| `LAYERS` count | exactly 1 |
| Supported CRS | `CRS:84`, `EPSG:4326`, `EPSG:3857`, `EPSG:3067`, `EPSG:3035` |
| Supported `FORMAT` (GetMap) | `image/png`, `image/jpeg`, `image/webp` |
| Supported `FORMAT` (GetLegendGraphic) | `image/png`, `image/jpeg`, `image/webp` |
| Supported `INFO_FORMAT` (GetFeatureInfo) | `text/plain` (default), `application/json`, `text/html` |

## OGC API - Maps

REST-based map image API. Maps shares the `MapEngine` trait, render semaphore, rendered-image cache, and style/colormap configuration with WMS and Tiles — only the HTTP layer differs.

### Routes

| Route | Description |
|-------|-------------|
| `GET /maps/collections/{id}/map` | Render with the default style |
| `GET /maps/collections/{id}/styles/{styleId}/map` | Render with a named style (defined under `[wms]`) |
| `GET /maps/collections/{id}/styles` | List available styles for a collection |
| `GET /maps/collections/{id}` | Collection metadata (extent, styles, supported CRS) |

### Collection Metadata: Native Grid

A raster collection's description in Maps, Tiles and the shared root says
which grid its data lies on (#1237):

- **Lat/lon grids:** `extent.spatial.grid` in CRS84 degrees.
- **Registered CRS stated by the source:** when the source states the EPSG
  code of the `storageCrs` (a TM35FIN GeoTIFF's EPSG:3067), the extent adds
  the standard `storageCrsBbox` and a cell-centred `grid` in that CRS.
- **Any grid that is not lat/lon:** the extension member
  `extent.spatial["meteocore:nativeGrid"]`, which is not part of an OGC
  standard. It gives the CRS as the source's EPSG URI or else WKT2,
  `cellsCount`, `resolution` with its `unit`, and the `bbox` of the outer
  cell edges, x then y. A MEPS collection, for example, states its 949 ×
  1069 cells of 2.5 km on its Lambert conformal conic.

OGC API Maps requires a `storageCrs` to be a URI or safe CURIE, and renders
the default map in it. So a CRS without an EPSG code is never advertised
as `storageCrs`, and the member changes no `storageCrs`, `crs` or default
map CRS. The collection page shows the resolution, for example "2.5 km ×
2.5 km · 949 × 1069 cells", with the CRS's name. Details are in the
[api-common README](crates/api-common/README.md#native-grid).

### Query Parameters

| Parameter | Required | Default | Description |
|-----------|----------|---------|-------------|
| `bbox` | no | the collection's spatial extent | Four values in the `bbox-crs` axis order: `west,south,east,north` for CRS84, latitude first for EPSG:4326, northing first for EPSG:3035. A geographic west > east is a box crossing the antimeridian: `170,10,-170,20` renders the 20° across 180°, as `170,10,190,20` does; both longitudes of such a box must be within ±180. A projected box's lower corner must lie below and left of its upper corner. Six values (a 3D box) are a 400. GeoTIFF and Zarr sources stored in −180…180 do not yet render past 180° and show nodata there. Not with `center` or a spatial `subset` (400). |
| `bbox-crs` | no | CRS84 | Any CRS the collection lists in `crs`, as a URI, its `https` form, a safe CURIE (`[EPSG:3857]`) or a short code (`CRS:84`, `EPSG:4326`, `EPSG:3857`, `EPSG:3067`, `EPSG:3035`). Ignored without `bbox`. |
| `subset` | no | — | Repeatable or comma-separated `axis(low:high)` / `axis(value)`. Spatial: `Lon`/`Lat` (also `Long`, `Longitude`, `Latitude`) in a geographic `subset-crs`, `E`/`N` (also `X`, `Easting`, `Y`, `Northing`) in a projected one, each an interval; an axis left out, or `*`, keeps the extent's edge; a `Lon` low above its high crosses the antimeridian; an interval entirely outside its axis is a 404. Time: `time` (also `t`) with double-quoted RFC 3339 values, partial dates or `*`, selecting as `datetime` does; an instant outside the time axis is a 404. Any other axis is a 400. |
| `subset-crs` | no | CRS84 | The CRS of a spatial `subset`, in the forms `bbox-crs` takes. Ignored without one. |
| `center` | no | — | Two coordinates in the `center-crs` axis order. `width` and `height` then set the size, and the extent follows at the collection's native resolution (outside the storage CRS, the native cell's size at the centre) or `scale-denominator`. Not with `bbox` or a spatial `subset` (400). |
| `center-crs` | no | CRS84 | The CRS of `center`, in the forms `bbox-crs` takes. Ignored without `center`. |
| `width` | no | see description | Image width: a positive integer up to 8000. Over an area (`bbox`, a spatial `subset` or the default extent), an omitted side keeps square pixels and with both omitted the longer side is 1024. With `center`, or `scale-denominator` and no area, it sizes the map around the point: omitted, it is `height`'s value, else 1024. |
| `height` | no | see description | Image height, as `width`. |
| `scale-denominator` | no | — | A positive number on the standard 0.28 mm pixel: one pixel spans scale × 0.28 mm on the ground at the map centre. With `bbox` or a spatial `subset` it derives the size, and is a 400 with `width` or `height`; otherwise it sets the extent around `center`, or the extent's centre. |
| `crs` | no | the collection's `storageCrs`, else CRS84 | Output CRS: CRS84, EPSG:4326, EPSG:3857, EPSG:3067 or EPSG:3035, in the forms `bbox-crs` takes. The storage CRS is the default when it is one of these. |
| `datetime` | no | latest | An RFC 3339 instant, snapped to an available time step, or an interval (`a/b`, `../b`, `a/..`), rendering the latest time step inside it; an interval holding none is a 404. Not with `subset=time(…)` (400). |
| `elevation` | no | the engine's default level | One vertical level as a number: a radar elevation angle in degrees, or a pressure or model level. Each engine sets its default and how a level is matched. On a collection with no vertical dimension, or not a finite number: 400. |
| `f` | no | `image/png` | `image/png`, `image/jpeg`, or `image/webp` |
| `parameter-name` | no | engine default | Selects a parameter on multi-parameter raster engines (GRIB, multi-param QueryData), or an RGB composite of a satellite collection, which renders with the `default` style only (another style is 404). The valid names are the keys of the collection's `parameter_names`. Without it, a multi-parameter collection's default parameter is drawn with that parameter's own style, so the map and the style legend are the ones naming it gives. Single-parameter engines ignore the value. Unknown names against a multi-parameter engine return 400. Non-OGC for OGC API - Maps today, but the `/preview` SPA dropdown depends on it. |
| `bgcolor` | no | `0xFFFFFF` | The background colour: `0xRRGGBB`, `#RRGGBB` (`%23` in a URL) or a W3C web colour name such as `SteelBlue`, any case. With it, the map is opaque unless `transparent=true`. Anything else is a 400. |
| `transparent` | no | `true` without `bgcolor`, else `false` | `true` keeps the map's alpha: areas with no data are fully transparent, in the `bgcolor`'s colour when one is given. `false` composites the map onto `bgcolor`: areas with no data take it and semi-transparent colours blend onto it. JPEG, which has no alpha, is always opaque. Not `true` or `false` (any case): 400. |
| `void-color` | no | `bgcolor` | The colour of the parts of the map outside its CRS: rows past a pole in CRS84 or EPSG:4326, and what lies past the projection's area in EPSG:3067 or EPSG:3035. Web Mercator has none. Forms as `bgcolor`. |
| `void-transparent` | no | `transparent` | Whether those parts are transparent, as `transparent` says of areas with no data. |
| `quality` | no | see description | MeteoCore extension: encoder quality, an integer from 1 to 100, for `image/webp` and `image/jpeg`. WebP 1–99 is lossy, 100 lossless; without it WebP uses the collection's `[wms] webp_quality`, else lossless. JPEG defaults to 85. With `image/png`, or out of range: 400. |

Any other query parameter, a misspelling such as `heigth` included, is a 400 naming these, on the per-API routes and at the shared root alike. So is one given twice, such as `width=1&width=2`; only `subset` repeats. The style legend, `…/styles/{styleId}/legend`, takes `f` (`json`, the default, or `png`) and `parameter-name`, under the same rules. On the metadata routes, the landing page, `/conformance` and `/collections/{id}`, an `f` given twice is the same 400, per API and at the shared root, and `/collections` answers a repeated discovery parameter so too. The styles list is served only as JSON: it takes only `f`, as `json` or `application/json`. Any other value, `html` and `png` included, is a 400 naming the supported format; another parameter, or `f` given twice, is a 400 naming `f`. Each of these 400s is JSON, or an HTML page when the request asked for HTML: the first `f` is `html`, or there is no `f` and `Accept` ranks `text/html` first ([#1132](https://github.com/mrauhala/meteocore/issues/1132)).

`width × height`, given or derived, is additionally capped at `MAX_MAP_PIXELS = 64,000,000` (= 8000²), so a request at the per-dimension cap never trips the pixel cap with a confusing second error. A derived size over a cap is a 400 naming what set it. See also [Map requests](#map-requests-ogc-api---maps).

### Responses

PNG/WebP responses are RGBA, transparent where there is no data unless the background parameters make them opaque. JPEG is RGB. Each successful response carries:

- `Content-Type: image/png|image/jpeg|image/webp`
- `Content-Crs:` OGC URI of the output CRS
- `Content-Bbox:` the rendered frame's corners, in the output CRS's axis order
- `Content-Datetime:` the instant rendered, on a collection with a temporal extent
- `ETag:` FNV-1a hash of the encoded response body — changes whenever the rendered pixels change, regardless of whether the cache key changed. This is what makes a server-side fix (e.g. colormap correction) invalidate stale browser caches instead of letting them serve infinite `304`s.
- `Cache-Control: public, max-age=86400, immutable` when the engine draws exactly the instant requested, from an engine without model runs; `public, max-age=60, must-revalidate` otherwise, an instant snapped to another time step, intervals, `*` and every instant of an engine with model runs included (Maps names no run, and a newer run re-covers the instant)
- `X-Cache: HIT | MISS | EMPTY | ERROR` for observability. Set on every 200 and 304 response: `HIT` for cache-hit revalidations, `MISS` for post-render revalidations, `EMPTY` for empty-image fast-paths, `ERROR` for the WMS error-tile fallback. The 304 carries the same label the 200 would, so revalidations stay in their original dashboard category. Operators can grep by value rather than reasoning about header absence.

`If-None-Match` is evaluated against the content-derived ETag from the cache hit or the freshly-rendered bytes — not before the cache lookup. An overloaded render semaphore returns `503 Service Unavailable` with the fixed body `{"code":"ServerBusy","description":"Server busy, try again later"}`. Internal errors return 500 with a redacted body; the original detail is captured via `tracing::warn!` for operators.

### Differences from WMS

- REST paths instead of `REQUEST=`/`LAYERS=` query parameters
- `bbox` follows `bbox-crs` (CRS84, lon/lat, by default), not the output `crs`; a CRS's own axis order applies, so EPSG:4326 is latitude first in both
- Multi-parameter selection uses `?parameter-name=`, not `LAYERS=collection/param`
- Errors are JSON, not `ServiceExceptionReport` XML
- An unknown query parameter is a 400 naming the accepted ones, where WMS ignores it: upper-case names such as `BBOX`, WMS names such as `styles` or `layers`, and cache-busters such as `_` included

### Conformance Classes

`core`, `collection-map`, `styled-map`, `background`, `spatial-subsetting`, `scaling`, `datetime`, `crs`, `png`, `jpeg`. WebP is implemented but no `webp` conformance class is declared (none exists in the OGC API - Maps 1.0 spec). Map Tilesets (`tilesets`) is declared at the shared root only, where map tiles sit under the map resource (`/collections/{id}/map/tiles`); this per-API service links map tilesets in `/tiles` instead.

## OGC API - Tiles

Serves raster data via `MapEngine` (sharing styles, semaphore, and rendered-image cache with WMS/Maps) and vector data via `FeatureEngine`. The same tile URL serves both — the response type is chosen by `?f=`.

### Routes

| Route | Description |
|-------|-------------|
| `GET /tiles/tileMatrixSets` | List supported tiling schemes |
| `GET /tiles/tileMatrixSets/{tileMatrixSetId}` | Tiling scheme definition (matrices, CRS, scale denominators) |
| `GET /tiles/collections/{id}` | Collection metadata (`dataType: map` or `vector`, TMS links, styles) |
| `GET /tiles/collections/{id}/tiles` | List tilesets for a collection, including `tileMatrixSetLimits` per zoom |
| `GET /tiles/collections/{id}/tiles/{tms}` | Tileset metadata for one tiling scheme: tiling-scheme link, templated tile links, limits (each list entry links here as `self`) |
| `GET /tiles/collections/{id}/tiles/{tms}/{z}/{row}/{col}` | Get a tile (raster default, MVT via `?f=mvt`) |
| `GET /tiles/collections/{id}/styles/{styleId}/tiles/{tms}/{z}/{row}/{col}` | Get a styled raster tile; `?f=mvt` is rejected here |

Tiles are 256×256 pixels; `width`, `height` or `scale-denominator` resize a map tile over the same area. Tile coordinates follow OGC convention: `tileRow` is Y top-to-bottom, `tileCol` is X left-to-right.

### Supported TileMatrixSets

| ID | CRS | Layout | Notes |
|----|-----|--------|-------|
| `WebMercatorQuad` | EPSG:3857 | 1×1 at z=0, doubling per zoom | Standard web-map scheme (Google/OSM) |
| `WorldCRS84Quad` | CRS:84 | 2×1 at z=0, doubling per zoom | Geographic (lon/lat) |

Both support `tileMatrix` 0–24 (capped by `MAX_ZOOM_LEVEL`). `tileMatrixSetLimits` advertised on `/collections/{id}/tiles` cover zooms 0 through `DEFAULT_MAX_ZOOM = 18`, which is sufficient for every collection currently shipped; clients may still request 19–24 directly.

### Query Parameters

| Parameter | Required | Default | Description |
|-----------|----------|---------|-------------|
| `f` | no | `image/png` | Raster: `image/png`, `image/jpeg`, `image/webp`. Vector: `mvt` or `application/vnd.mapbox-vector-tile`. |
| `datetime` | no | latest | RFC 3339 instant or interval (`a/b`, `../b`, `a/..`). Map tiles: an instant snaps to an available time step, an interval renders the latest step inside it, none inside is `204`. Vector tiles: the features intersecting it, and those without a time. Not with a time `subset` |
| `subset` | no | — | `datetime(…)` only: double-quoted RFC 3339 values, partial dates (`yyyy` … `yyyy-mm-ddThh:mmZ`) or `*`, an instant or `low:high`, selecting as `datetime` does. Entirely outside the time axis (a vector collection's temporal extent): `204`. Any other axis: 400 |
| `width`, `height` | no | 256 | Map tiles only: the image's pixels over the tile's area, a positive integer up to 8000 (`width × height` up to 64 000 000); one alone keeps square pixels |
| `scale-denominator` | no | — | Map tiles only: the image size at this scale (0.28 mm pixels, ground metres at the tile's centre). Not with `width` or `height` |
| `parameter-name` | no | engine default | Same semantics as Maps `parameter-name`. Map tiles only. |
| `quality` | no | see description | Raster only, same semantics as Maps `quality`: 1–100 for `image/webp` (100 = lossless, default the collection's `[wms] webp_quality`, else lossless) and `image/jpeg` (default 85). With `image/png`, out of range or on a vector tile: 400. |

`tileMatrix > 24` returns 400, as does a `tileMatrix`, `tileRow` or `tileCol` that is not a non-negative integer, naming it. Tile coordinates outside the matrix (e.g. `row=1` at `z=0` on `WebMercatorQuad`) return 404. Any other query parameter is a 400 naming the accepted ones; a vector tile takes only `f`, `datetime` and `subset`. So is one given twice; only `subset` repeats. The style legend, `/tiles/collections/{id}/styles/{styleId}/legend`, takes `f` (`json`, the default, or `png`) and `parameter-name`, under the same rules. On the landing page, `/conformance` and `/collections/{id}`, an `f` given twice is the same 400, and `/collections` answers a repeated discovery parameter so too. The tileset and tile matrix set routes are served only as JSON: they take only `f`, as `json` or `application/json`. Any other value, `html` and `png` included, is a 400 naming the supported format; another parameter, or `f` given twice, is a 400 naming `f`. As on Maps, each of these 400s is an HTML page when the request asked for HTML, and JSON otherwise ([#1132](https://github.com/mrauhala/meteocore/issues/1132)).

### Raster Tiles

Raster requests resolve a style (the `default` style for the unstyled route, or the path-specified `styleId`), then run the same render pipeline as WMS/Maps:

1. TMS → bbox conversion (Mercator math for `WebMercatorQuad`, linear lon/lat for `WorldCRS84Quad`).
2. ETag check / rendered-cache check.
3. On miss: acquire render permit (timed out → 503), call `MapEngine::get_raster_tile()` with the TMS-derived `output_crs`, colorize, encode.
4. Empty (all-nodata) tiles return a memoized empty image of the tile's size in the requested format and quality, with `X-Cache: EMPTY` and that `Content-Type`: its background, transparent in PNG and WebP by default, white in JPEG, which has no alpha, or the `bgcolor`. No cache insert.

Successful responses include `Content-Type`, `Content-Crs` (OGC URI for the TMS's CRS), `ETag`, `Cache-Control` (`max-age=86400, immutable` when the engine draws exactly the instant requested, `max-age=60, must-revalidate` otherwise, a snapped instant included), `OGCAPI-datetime` (the instant rendered, on a collection with a temporal extent) and `X-Cache: HIT|MISS|EMPTY`. The rendered cache keys on the time step rendered, so every selection resolving to one step shares its tile.

### Vector Tiles (MVT)

When `?f=mvt` (or `?f=application/vnd.mapbox-vector-tile`) is requested against a collection backed by a `FeatureEngine` (GeoJSON, PostGIS, CSV's feature mode, CAP, nowcast cells, …), or the shared root's `…/tiles/…` route is, the handler converts the tile bbox into a `FeatureQuery`, encodes the result via `ds-mvt`, and returns Mapbox Vector Tile bytes. The layer name in the MVT payload is the collection ID, matching the convention used by `mapbox-vector-tile-js` (bundled in MapLibre GL JS).

| Behavior | Detail |
|----------|--------|
| Feature limit | `MAX_FEATURES_PER_TILE = 50,000`. Exceeding it returns **422 Unprocessable Content** (`tile-too-dense`) — the request is well-formed but the data can't be served at that scale. Raise the collection's `minzoom` or narrow the bbox. |
| Polygon clipping | Features are clipped to a buffered tile envelope (1/16 of `extent`, matching MapLibre's default source-layer buffer) so seams between adjacent tiles remain invisible. |
| ETag | Content-derived (FNV-1a over the encoded bytes) — a data change yields different bytes and therefore a different ETag, so clients holding the old one revalidate. |
| Time | `datetime` or `subset=datetime(…)` becomes the `FeatureQuery` interval (an instant is `start == end`): the engine keeps the features whose temporal geometry intersects it, and those without one. A time subset entirely outside the collection's temporal extent is `204`; a collection without a time dimension is not filtered. |
| Cache | `Cache-Control: public, max-age=300`. Cached in a separate `VectorTileCache` (not the raster `RenderedCache`), keyed by collection + TMS + z/x/y + properties hash + `FeatureEngine::data_version()` + the features selected, so a reload/refresh produces a clean miss instead of an infinite-revalidate loop and a tile for one time is never served for another. Requests whose `datetime` values select the same features share one tile: each new value costs one feature query, never a second encode. Concurrent requests for one missing tile share one query and one encode, which run on when a client disconnects. |
| Empty | A tile with no matching feature is a `200` MVT holding the empty layer (Tiles `/req/core/tc-error` B). |
| Styled route | `?f=mvt` is rejected on `/styles/{styleId}/tiles/...` with 400 — vector tiles aren't styled server-side. |
| Admission | The feature query and the encode each take a render slot, the pool WMS and Maps share, and each has the render deadline (`MC_RENDER_TIMEOUT_MS`). The encode also reserves its estimated memory, which follows the tile's vertices and properties, from `[memory.caches] render_budget`; a tile estimated over the whole budget reserves all of it. A full queue or an expired wait is a 503 with `Retry-After: 1`. |

### Conformance Classes

`ogcapi-tiles-1`: `core`, `tileset`, `tilesets-list`, `geodata-tilesets`, `datetime`, `png`, `jpeg`, `mvt`. `tms-2.0`: `tilematrixset`, `json-tilematrixset`. WebP is implemented but has no conformance class. DateTime covers map and vector tiles ([#794](https://github.com/mrauhala/meteocore/issues/794)). At the shared root the Tiles block also declares OGC API - Maps `tilesets`: map tiles sit under the map resource there and take the Maps Scaling and Background parameters.

## Caching

### Rendered Image Cache (Tier 2)

Separate from the GeoTIFF source tile cache (Tier 1). Caches final PNG/JPEG/WebP bytes. Shared across WMS, Maps, and Tiles APIs.

- Default size: 256 MB, configured server-wide via **`[server] rendered_cache_mb`**; `0` disables it. The deprecated per-collection `[wms] rendered_cache_mb` still sizes it while the `[server]` key is unset: the largest value among the WMS, Maps and Tiles collections wins, so the order of the collections cannot change it ([#1028](https://github.com/mrauhala/meteocore/issues/1028)). On a live deployment's WMS traffic, a replay of a day's repeated requests gained nothing from 512 MB, and most hits reuse an image rendered within the last 25 minutes, which 256 MB holds ([#1010](https://github.com/mrauhala/meteocore/issues/1010)).
- Every successful render is inserted on its first render. Hits come from views requested again: a fixed display cycling its animation frames, a client's default view, Tiles `z/x/y`, and a `TIME` that resolves to a timestep already rendered for the same view, such as a frame not ingested yet. With viewport WMS clients a few % is expected; the meta-tile cache below holds the work they share.
- Cache key: quantized bbox (6 decimal places) + layer + style + format with its encoder quality + width + height + CRS + time + parameter
- Lock-free concurrent LRU (uses `quick_cache`)
- No TTL — immutable data. A reload keeps the warm cache and evicts only the entries of the collections it rebuilds; a new size resizes it in place, keeping the tiles that fit, unless a new cache at that size would have fewer shards or over four times as many. A change to the global style inputs starts it empty.
- Error tiles and empty tiles (all nodata) are NOT cached.
- MVT vector tiles use a separate `VectorTileCache` (content-derived ETag, `Cache-Control: max-age=300`); they are NOT subject to `rendered_cache_mb`.

### Meta-Tile Cache (Projected WMS)

A fullscreen WMS client requests an arbitrary bbox + size per pan/zoom, so the Tier-2 rendered cache (keyed on the exact bbox) rarely hits. For EPSG:3857/3067/3035 GetMap, the WMS handler instead decomposes each request into fixed 256×256 tiles on a CRS-specific grid, renders and caches *those* (decoded RGBA), and resamples them to the exact viewport — so the expensive decode/projection/colorize work is cached at tile granularity and reused across overlapping views.

- Default size: 1024 MB, configured server-wide via **`[server] metatile_cache_mb`** (it is a single global cache, not per-collection); **set to 0 to disable** meta-tiling (reverts to a direct single-shot render, reload-reversible). Consumed by the WMS GetMap path today; Maps/Tiles render directly and would share this cache when meta-tiling extends to them.
- Cache key: grid CRS + layer + parameter + style + time + elevation + reference time + content version + ladder level + tile col/row.
- An RGB composite layer caches its composed RGBA tiles the same way, keyed on the composite's name and the scan all its bands are read from.
- Resolution ladder: half-octave steps, snapped to the coarsest step no coarser than the request. EPSG:3857 keeps its WebMercatorQuad alignment. EPSG:3067/3035 use internal metre grids with origin (0,0) and a base resolution of 128000 m/px, including exact 1000/500/250 m/px levels. These internal grids do not add new OGC API Tiles matrix sets.
- Assembly uses nearest-neighbour sampling to preserve discrete palettes. Non-aligned resolutions may sample a finer intermediate grid, as on the Web Mercator path.
- Geographic/unsupported CRSs, degenerate bounds, excessive tile counts, and over-zoomed requests fall back to direct rendering.
- Panning reuses tiles, but a cold request can cost more because it renders complete covering tiles. See the [projected WMS pan measurements](docs/performance/projected-wms-pan.md).
- Distinct from the per-collection GeoTIFF source tile cache (`tile_cache_*`).

### HTTP Cache Headers

| Scenario | Cache-Control | ETag |
|----------|---------------|------|
| Request with a timestamp the engine draws exactly, from a fixed run | `public, max-age=86400, immutable` | Yes |
| Request without timestamp (latest), with one snapped to another time step, or on a layer with model runs without a `DIM_REFERENCE_TIME` it draws | `public, max-age=60, must-revalidate` | Yes |
| GetFeatureInfo | As a map request: `immutable` only with a timestamp the engine draws exactly from a fixed run on content it never revises, and only for an answer; a null value or band, or no feature, revalidates | No |
| GetLegendGraphic | `public, max-age=86400, immutable` | No |
| Metadata endpoints | No cache headers | No |

The URL of a snapped timestamp draws another frame once one lands or the window slides, so it stays revalidating. A run is fixed when the engine keeps none, or when `DIM_REFERENCE_TIME` names the run the engine draws: without one, a newer forecast run or nowcast generation re-covers the timestamp. The header is each request's own: a snapped and an exact request share the step's cached image.

## OpenAPI and Swagger UI

Each OGC API serves a dynamic OpenAPI 3.0.3 specification and a Swagger UI:

| API | OpenAPI spec | Swagger UI |
|-----|-------------|------------|
| EDR | `/edr/api` | `/edr/api/docs` |
| Features | `/features/api` | `/features/api/docs` |
| Maps | `/maps/api` | `/maps/api/docs` |
| Tiles | `/tiles/api` | `/tiles/api/docs` |

OpenAPI specs are generated dynamically from configured collections. A spec takes only `f` and is OpenAPI JSON whatever its value; another query parameter, or `f` given twice, is a JSON 400 naming `f`. WMS uses XML GetCapabilities for service description.

## Admin, Health & Metrics

### Dynamic Collection Reload

`POST /admin/collections/reload` re-reads `config.toml` (and `collections_dir` if configured), creates new engines, and atomically swaps them into the running server. If the reload produces zero working collections, the old state is preserved. A request that arrives while another reload runs waits up to 2 seconds for it: if that reload ends in time, this request then runs a reload of its own; otherwise it answers 409. A WIS2-fed CAP or BUFR collection whose config changed gets a new engine that takes over, in memory, every alert or report the replaced engine had received, with or without `state_dir`.

### Memory and caches

`GET /admin/cache-plan` lists every cache and admission budget the server holds, its size, and where that size came from. It takes the same `ADMIN_TOKEN` as the reload endpoint:

```bash
curl -s -H "Authorization: Bearer $ADMIN_TOKEN" http://localhost:8000/admin/cache-plan
```

- `caches` and `budgets` hold one object each: `id`, its `/metrics` family (`metatile_cache` for `metatile_cache_bytes`, `geotiff_decode` for `geotiff_decode_capacity_bytes`); `scope`, which is `process`, `engine` (one per process for the collections of one engine type), `collection`, or `source` (a GRIB source, shared by its level collections); `engine`; `collection`; `capacity_bytes`; `source`; `used_bytes`, which a budget has reserved now; and for caches `entries`, `hits` and `misses` since the cache was built.
- `source` says where the size came from: `default`, `env:MC_…`, `config:[memory.caches] …` or `config:[server] …`, `collection:[grib] grid_cache_mb` and the like, `bounds:<key>` for a key's `{ min, max }`, with the range in `floor_bytes` and `ceiling_bytes` (null otherwise), `derived:[grib] message_cache_mb`, computed from that key, `constant`, fixed in code, or `plan:auto`, the size the [memory plan](#memory-memory) gave it in `[memory] mode = "auto"`. `configured_bytes` is the size its settings give it: its default, unless a key or variable sets it; `capacity_bytes` differs from it only while the plan's size is applied, or where a shrink stopped short. The MVT cache (128 MiB) and the solid-image memo (32 MiB) are constants, and so is the empty tile cache of a local GeoTIFF collection, which reads its files through the page cache. A GRIB point-index cache with no `point_index_cache_mb` takes 25 % of `message_cache_mb` and reads as `derived:` when that is a size set and the share is above its 16 MiB default; with a range there, it is left to the plan like the message cache, and reads as `default`. A key set reads as its key, even at its default value.
- `totals` counts the caches and the budgets, with their capacity and use. Capacity is not memory: a cache allocates as it fills, and a budget is reserved only while work runs.
- `memory` repeats the process and allocator gauges of `/metrics` (`process_resident_memory_bytes`, `jemalloc_*_bytes`), `null` where they cannot be read: RSS and swap off Linux.
- A cache's `churn` counts, since it was built, the bytes it admitted for keys not resident (`inserted_bytes`), the inserts it refused because the entry outweighs its shard's hot target (`refused`), the entries it evicted from the cold and hot rings (`evictions`) and their bytes (`evicted_bytes`), the reads that went around it (`bypasses`: a GRIB window larger than the grid cache), and, for a cache that keeps a ghost ring, `ghost_hits`: misses whose key it evicted within 0.5, 1 or 2 times its capacity of evictions, cumulative. `prewarmed` marks a cache filled ahead of its reads (PVOL pixels, GeoTIFF tiles, a GRIB message cache with `prewarm` on). `fills` and `fill_seconds` count the fills that produced a value and the time they took (#1314): a missed entry computed, read or fetched until inserted. A fill that fails counts nothing, nor does a request that waited for another's fill; the mean is the cache's miss cost.
- A cache whose engines know what it must hold for their data has its demand: `demand_bytes`, `demand_rule` (how it is computed), `demand_kind` (`floor` for the PVOL pixel cache, whose pre-warm is only part of what it holds, else `demand`), `suggested_bytes` (the demand plus 15 %, or the floor, in whole MiB) and `demand_inputs`, each collection's part with the facts it comes from. The engines compute it from what their polls load, never per request: the satellite scans in each time window, the PVOL pre-warm set (twice it), the station grids computed ahead, 16 fields of a GRIB source's grid and 16 of its messages, 16 fields of a NetCDF grid, 16 inner chunks of an Icechunk store, and every frame of a remote GeoTIFF collection at its mean encoded size. A local GeoTIFF collection and a plain Zarr store demand nothing: their tile and decoded caches stay empty. Caches that hold what requests ask for (meta-tiles, rendered images, decoded chunks) have none: `last_hour` says whether they need more. The fields are `null` where there is no demand. Nothing applies a suggestion.
- `planned_bytes` is the size the [memory plan](#memory-memory) gives the cache or budget, `planned_reason` why (`pinned`, `unreachable: …`, `demand + 15 %`, `working set`, `share by weight 45`, `size today`, `off: …`, `the floor of its range`, `held: …`, `scaled to the total`, `cut: …`, `fixed`, `floor: …`), and `expected_bytes` what the plan counts it at. The plan is computed at boot and after every accepted reload: an entry entered since has `null`. `plan` holds its `total_bytes` and `total_source`, `cgroup_low_bytes`, the `reserves` (`outside_bytes`, `heap_bytes`, `baseline` `measured` or `estimated`, `render_budget_bytes`, `read_budget_bytes` and the `read_budget` reserved, `slack_bytes`), `pool_bytes`, `expected_bytes`, `demand_bytes`, `floor_bytes`, `pinned_bytes`, `shortfall_bytes` and `cut`, its `mode`, and `changes`, what applying it resized or meant to when it was fitted, each with `id`, `kind`, `collection`, `from_bytes`, `to_bytes`, `target_bytes` and `reason`, `cleared` for a cache no collection can reach whose entries it dropped, and `held` when `to_bytes` is above the target (`warm`, a warm cache giving up a quarter of what it holds at most; `in place`, a shrink that stops in place; `refused`, a resize that stopped short; `gone`, an owner gone first), and `unapplied_bytes`, the capacity above the plan without holds; `null` when no total is known. In `auto` mode `planned_bytes` is the size applied, never below what the cache can take now. In `report` mode it resizes nothing.
- When a cache is configured below its demand, the server logs one WARN naming the cache, its size and where it came from, the rule, each collection's inputs, what the shortfall costs and the size to set. It warns again only when the size changes or the demand grows 15 % past the one it reported, so a demand that grows a little each poll, or hovers around the size, warns once; after the demand has dropped under 90 % of the size, a new shortfall warns afresh. A disabled cache (`0`) is never short.
- A cache's `last_hour` says whether it needs memory, from the counters `/metrics` scrapes sample every five minutes (without a scraper, since the previous plan read; `null` until a cache has five minutes of samples): `lookups` and `lookups_per_hour`, `hit_ratio`, `turnover_per_hour` (capacities admitted per hour), `cold_eviction_share` (evicted before a second use), `ghost_hit_share` by depth, `estimated_hit_ratio` of a cache 1.5, 2 or 3 times as large, a `caveat` for a pre-warmed cache, its `label`, and what more memory is worth (#1314): `fills`, `miss_cost_ms`, the mean time of those fills, and `value_ms_per_mib_hour` by depth, the fill time a MiB of 0.5, 1 or 2 × the capacity more would have saved an hour on average over that depth (the ghost hits within it, cumulative, × `miss_cost_ms` ÷ the MiB it adds). It is the average from the capacity up to each depth; the value of a step from one depth to the next is the ghost hits between them over the MiB between them. It is what moving memory between caches will rank on: a GRIB message, a remote GET of ~300 ms, is worth far more per MiB than a decoded grid, which rebuilds from it in milliseconds. Like the rest of `last_hour`, it is over the last hour of samples. The log block's line for a cache with fills timed in that window ends with the same figures:

  | Label | Meaning |
  |---|---|
  | `idle` | Under 60 lookups an hour: no demand yet, so fill and hit ratio say nothing |
  | `thrashing` | Turnover above 1 an hour, and ghost hits within 1 × capacity at least 20 % of misses: more memory helps |
  | `scan` | Turnover above 1 an hour, and ghost hits within 2 × capacity under 5 % of misses: a one-pass read evicts entries nobody asks for again; a bypass fixes it, not memory |
  | `churning` | Turnover above 1 an hour in a cache without a ghost ring, which cannot tell thrashing from a scan. To tell, give that cache a ring: `ByteBoundedCache::with_ghosts` where it is built |
  | `healthy` | Everything else: it can lend memory |

  Every cache the plan sizes keeps a ghost ring (#1314), all but the 32 MiB solid-image memo. A ring costs a hash and a stripe's lock on each miss and eviction, 10–20 ns, against misses that cost milliseconds. It remembers evictions back over twice the capacity, at most 2²⁰ of them per cache, in about 35 to 70 bytes of heap each: 50 MiB at the cap, measured. Only a cache of very small entries reaches it (the NetCDF chunk cache, whose OPeNDAP windows are under 1 KB). That heap is outside the caches' capacities: each cache's `ghost_ring_bytes` and the caches' total are in `/admin/cache-plan`, `cache_ghost_ring_bytes` on `/metrics` sums them, and the plan counts them with the stores in its measured heap. The thresholds are starting points.

  Which fills are timed: every `get_or_insert_with*` fill and every claim (`CacheFillGuard`) by `ds-cache` itself; at the call site, the meta-tile, rendered-image, vector-tile and 3D Tiles content caches, GeoTIFF tile fetches (a coalesced read counts each tile its share), PVOL pixel loads (one read and decode counts each moment it loads its share) and Icechunk payload reads. The rendered-image and 3D Tiles fills run from admission to the insert, so they leave out the queue. Every fill counts at its full cost, a pre-warm's included: the GRIB message cache's pre-warm and map read-ahead count their GET, and the PVOL cell-set warm-up of a window its volume's download, though they claim only after it. A cell set the poll builds from the newest volume it has just read for its own scan counts the decode and segmentation only, as a request miss on resident moments does. A well pre-warmed cache rarely misses, so its miss cost is mostly its pre-warm's. The exceptions, whose fills ahead of reads are not timed: the GeoTIFF COG pre-warm, the PVOL pixel pre-warm and its sibling decodes, and Icechunk ranges fetched ahead. The GRIB point-index cache times only the index build, not the read before it. A fetch that waits for the per-host or per-bucket request limit, or backs off after a 429 or an S3 bucket's 503 SlowDown, counts that wait in its fill.

The server logs the same list at INFO at boot and after every accepted reload: one line per cache and budget, grouped by scope, with its size in MiB and its source (and its configured size while the plan's applies), a cache's demand and suggested size, its planned size and why, the totals and the memory plan's total and reserves, and after a reload the old size of each one that changed. In `auto` mode a second INFO block names each size the plan changed, old → new, and why. A plan that cuts caches, or falls short, adds one WARN block. On `/metrics`, `cache_size_source{cache,collection,source}` is 1 for each entry, `memory_capacity_total_bytes{kind}` sums the capacities of the caches and of the budgets, `cache_demand_bytes{cache,collection}` is each cache's demand and `cache_demand_ratio{cache,collection}` that over its size, `cache_planned_bytes{cache,collection}` each entry's planned size, and `memory_plan_total_bytes`, `memory_plan_pool_bytes`, `memory_plan_shortfall_bytes` and `memory_plan_unapplied_bytes` the plan's total, pool, shortfall and what `auto` could not apply yet. The Grafana dashboard's Memory & admission tab shows them in its Cache plan row: the table's Planned and Demand columns, the Demand by cache panel, Memory plan, Plan against memory, Plan not yet applied, the planned and configured sums against the total and RSS. Its Rendering & caches tab shows each cache's churn and label in the Cache churn row.

Memory outside the caches has gauges too ([Memory outside caches](#prometheus-metrics)):

- The in-memory stores report the heap they hold: the BUFR report store, its metadata snapshot and its WIS2 deletion index, each WIS2 subscription's duplicate filter, the CAP accumulator, catalog and geocode lookup, the nowcast frames, the PVOL catalogs and the NetCDF open files. Each is an estimate weighed like a cache entry, from buffer capacities and map tables, except the nowcast frames, which are exact. A store computes its figure when it changes, so a scrape only reads it.
- Every admission budget reports `<budget>_reserved_peak_bytes`: the most it held at once since the previous scrape, which the scrape restarts. A burst between two scrapes shows in it, where `<budget>_reserved_bytes` samples only the scrape instant. With two Prometheus servers scraping one MeteoCore, each sees the peaks since the other's scrape.
- `process_start_time_seconds` gives the uptime that turns the cumulative counters into rates per hour: a cache with few lookups in a short uptime has had no demand yet.

The Memory & admission tab stacks RSS less the caches into the stores, the heap no gauge explains, allocator slack, dirty pages and memory outside jemalloc, lists each store per collection, and plots each budget's peak against its capacity.

### Health Endpoint

`GET /health` returns per-collection health status:

| Status | Meaning |
|--------|---------|
| `loading` | Configured, not built yet: the server serves from boot and each collection once it is built, a few at a time, a derived collection after its sources. Every API answers for it as for an unknown collection until then |
| `ready` | Engine loaded and has data |
| `degraded` | Engine loaded but no data yet, or none now: a radar site whose volumes left its source. Also a collection whose background polling panicked: it serves the data it had, and is `ready` again once polling has run on for two poll intervals and ten minutes. And a nowcast whose last three generations or more failed, until one succeeds |
| `failed` | Engine failed to load. `error` is one of `invalid configuration`, `source unavailable`, `source could not be read` and `failed to load`: the endpoint is public, so the full error is in the server log and in the answer of `POST /admin/collections/reload` only |

The overall `status` is `loading` while any collection is, else `healthy`, `degraded` or `unhealthy`. Returns HTTP 200 while collections load, so a container health check passes during a long boot, and 503 only once none is loading and every collection has failed; a server whose every collection failed then exits, unless each is a remote radar source it retries. `GET /health?loaded` is the readiness check: also 503 while collections load, until `[server] startup_readiness_grace_secs` (default 300) after the load started with some collection ready or degraded, and its `loaded` member says why it answers as it does (`settled`, `N still loading`, `N loading, none ready`, `grace elapsed, N still loading`). A load that never ends needs a restart: reloads keep answering 409 meanwhile, and `CollectionsLoading` fires. A reload requested while collections load answers 409; a `collections_dir` change the watcher sees then is applied once they have. Catalog and metadata documents (collection lists, landing pages, WMS GetCapabilities) carry `Cache-Control: no-cache` while collections load, so no cache keeps a partial list.

Entries can also carry the collection's temporal extent and two ages in seconds:

| Field | Meaning |
|-------|---------|
| `data_age_secs` | Now minus the newest data the collection serves: the newest timestep (GeoTIFF), the newest run's origin time (QueryData), the newest report (BUFR), the newest scan (satellite), the latest generation's anchor frame (nowcast), a radar site collection's newest volume (polar volumes; the source's site inventory has none). The `collection_data_age_seconds` gauge reports the same value, for a radar site labelled `alerting="false"`. It keeps growing when a feeder stalls even though the old files are still found. Absent while the collection holds no data, which `collection_has_data` 0 reports |
| `poll_age_secs` | GeoTIFF and QueryData: time since the last poll that found data. It grows while the source is unreachable or empty |

### Prometheus Metrics

`GET /metrics` returns Prometheus text format. It has no authentication: [`[server] ops_listen`](#server-config-fields) moves it off the public port to an address of its own. Scrapes within a second of each other share one body, built on the blocking pool. Path labels are the matched route template (e.g. `/edr/collections/{id}/position`), not the raw URL, so cardinality stays bounded. A per-collection cache's counters exist from the first scrape after its collection loads, at 0 before any lookup, so a hit ratio reads 0 rather than nothing. A reload that removes a collection removes every series labelled with it; a collection the reload rebuilds keeps its series. The `api` label names the serving API: a per-API route's mount (`edr`, `features`, `maps`, `tiles`, `wms`, `3dtiles`), or for the shared OGC API root the building block that served it (`maps`, `tiles`, `features`) and `common` for its discovery resources; empty for operational routes.

**HTTP:**

| Metric | Type | Labels | Description |
|--------|------|--------|-------------|
| `http_requests_total` | counter | method, path, status, api | Total HTTP requests. `method` is a standard method's name, else `OTHER`; `path` is `unmatched` for a request no route serves |
| `admin_auth_failures_total` | counter | outcome | Admin requests refused for a missing or wrong token. `outcome`: `unauthorized` (401), or `rate_limited` (429, past 60 failures in a minute). Both series exist from boot |
| `http_request_duration_seconds` | histogram | method, path, api | Request latency histogram |
| `http_response_bytes_total` | counter | method, path, api | Response body bytes sent |
| `wms_error_tiles_total` | counter | collection, reason | WMS GetMaps answered with the red error tile and HTTP 200, which no status code counts. `collection` is the bottom layer's; `reason`: `not_found` (the data the request named was gone), `invalid_request` (the engine refused the request, such as a source read over its pixel cap), `storage` (a source read failed), `internal` (any other); the `WmsErrorTiles` alert counts `storage` and `internal` only, `WmsRefusedTiles` the other two |

**Collections & health:**

| Metric | Type | Labels | Description |
|--------|------|--------|-------------|
| `collections_total` | gauge | — | Total configured collections |
| `collections_healthy` | gauge | — | Collections in ready state |
| `collections_degraded` | gauge | — | Collections in degraded state |
| `collections_failed` | gauge | — | Collections in failed state |
| `collections_loading` | gauge | — | Configured collections the startup load has not built yet; 0 once it settles |
| `poll_loop_panics_total` | counter | collection | Panics of the collection's background poll loop, 0 from its first poll loop on. Each is logged at ERROR and the loop started again, after 5 seconds, doubling with each panic in a row up to 5 minutes |
| `collection_data_age_seconds` | gauge | collection, alerting | Seconds since the newest data a collection serves, its `/health` `data_age_secs`; only collections that hold data. A radar site's series, and its two below, carry `alerting="false"`, which the freshness alerts leave out (see [Alerting](#alerting)); no other series has the label |
| `collection_has_data` | gauge | collection, alerting | 1 while a collection whose engine reports a data age (GeoTIFF, QueryData, BUFR, satellite, NetCDF, nowcast, polar-volume site) holds data, 0 when it holds none: it never loaded any, or all of it aged out of a satellite `time_window`, a BUFR `retention` or a polar-volume source's window. Alert on it next to the data age, which has no series then |
| `collection_expected_interval_seconds` | gauge | collection, alerting | How often the collection's data arrives, measured on the timeline its data age is: the median spacing of the newest six timesteps (GeoTIFF), runs (QueryData, NetCDF with runs), valid times (NetCDF without runs), distinct report times (BUFR), scans (satellite), generations (nowcast) or volumes (polar-volume site). The collection's `expected_interval` wins. No series below two timesteps without one |
| `collection_expected_delay_seconds` | gauge | collection | How late the collection's data arrives, on the timeline its data age is: the median, over the newest 24 arrivals the server observed, of when it first served a timestep minus that timestep's timestamp, the engine's poll included. Timed every 10 s, whether or not anything scrapes. Data held at boot, or scanned by an engine a reload rebuilt, is not an observed arrival: no series until a timestep arrives after the server starts. A rebuilt engine keeps its collection's delays. Negative for data that arrives ahead of its timestamp. Radar sites have none |

**GeoTIFF tile cache** (per-collection, compressed byte cache for remote COGs; every GeoTIFF collection has the series, a local one with capacity 0):

| Metric | Type | Labels | Description |
|--------|------|--------|-------------|
| `tile_cache_hits_total` | counter | collection | Tile cache hits |
| `tile_cache_misses_total` | counter | collection | Tile cache misses |
| `tile_cache_bytes` | gauge | collection | Bytes currently held |
| `tile_cache_capacity_bytes` | gauge | collection | Configured capacity |
| `tile_cache_entries` | gauge | collection | Number of cached entries |

**Rendered image cache** (global, shared across WMS/Maps/Tiles):

| Metric | Type | Labels | Description |
|--------|------|--------|-------------|
| `rendered_cache_hits_total` | counter | — | Rendered image cache hits |
| `rendered_cache_misses_total` | counter | — | Rendered image cache misses |
| `rendered_cache_bytes` | gauge | — | Bytes currently held |
| `rendered_cache_capacity_bytes` | gauge | — | Configured capacity |
| `rendered_cache_entries` | gauge | — | Number of cached entries |

**Meta-tile cache** (global, Web Mercator WMS decoded-RGBA tiles):

| Metric | Type | Labels | Description |
|--------|------|--------|-------------|
| `metatile_cache_hits_total` | counter | — | Meta-tile pixel cache hits |
| `metatile_cache_misses_total` | counter | — | Meta-tile pixel cache misses |
| `metatile_cache_bytes` | gauge | — | Bytes currently held |
| `metatile_cache_capacity_bytes` | gauge | — | Configured capacity |
| `metatile_cache_entries` | gauge | — | Number of cached entries |

**GRIB grid cache** (per-source, shared by its level collections):

| Metric | Type | Labels | Description |
|--------|------|--------|-------------|
| `grid_cache_hits_total` | counter | collection | Grid cache hits |
| `grid_cache_misses_total` | counter | collection | Grid cache misses |
| `grid_cache_bytes` | gauge | collection | Bytes currently held |
| `grid_cache_capacity_bytes` | gauge | collection | Configured capacity |
| `grid_cache_entries` | gauge | collection | Number of cached entries |
| `grid_cache_bypass_total` | counter | collection | Field reads that went around the grid cache: a window of more fields than it holds, read without inserting. Neither hits nor misses |

**3D Tiles content cache** (global, encoded `.pnts`/`.glb`/voxel bytes):

| Metric | Type | Labels | Description |
|--------|------|--------|-------------|
| `tiles3d_content_cache_hits_total` | counter | — | 3D Tiles content cache hits |
| `tiles3d_content_cache_misses_total` | counter | — | 3D Tiles content cache misses |
| `tiles3d_content_cache_bytes` | gauge | — | Bytes currently held |
| `tiles3d_content_cache_capacity_bytes` | gauge | — | Configured capacity |
| `tiles3d_content_cache_entries` | gauge | — | Number of cached entries |

**PVOL voxel-grid cache** (global, polar-resampled voxel grids):

| Metric | Type | Labels | Description |
|--------|------|--------|-------------|
| `pvol_voxel_grid_cache_hits_total` | counter | — | Voxel-grid cache hits |
| `pvol_voxel_grid_cache_misses_total` | counter | — | Voxel-grid cache misses |
| `pvol_voxel_grid_cache_bytes` | gauge | — | Bytes currently held |
| `pvol_voxel_grid_cache_capacity_bytes` | gauge | — | Configured capacity |
| `pvol_voxel_grid_cache_entries` | gauge | — | Number of cached entries |

**Other caches** (the same five families as the caches above, `entries` where noted):

| Metric prefix | Labels | Cache |
|---------------|--------|-------|
| `vector_tile_cache_*` | — | MVT tiles of every Tiles collection, 128 MiB; with `entries` |
| `solid_image_cache_*` | — | The encoded all-nodata images and WMS error tiles, 32 MiB; with `entries` |
| `zarr_object_cache_*` | collection | A plain Zarr store's objects, `[zarr] cache_mb` |
| `zarr_icechunk_payload_cache_*` | collection | The compressed chunk ranges an Icechunk repository reads, `[zarr] cache_mb`; a miss is a storage request |

**Cache churn** (every cache family above and every other `*_cache_hits_total` family, with a `collection` label where the family has one; [`/admin/cache-plan`](#memory-and-caches) turns them into a label per cache):

| Metric | Type | Labels | Description |
|--------|------|--------|-------------|
| `*_cache_evictions_total` | counter | ring | Entries evicted. `cold`: never read since inserted, once the cache is full; `hot`: read since. Refused inserts and new values of a resident key are not evictions |
| `*_cache_evicted_bytes_total` | counter | — | Bytes of the entries evicted |
| `*_cache_inserted_bytes_total` | counter | — | Bytes admitted for keys not resident. Turnover per hour is `3600 × rate / capacity_bytes` |
| `*_cache_refused_total` | counter | — | Inserts refused: the entry outweighs its shard's hot target |
| `*_cache_ghost_hits_total` | counter | depth | Misses of a key evicted within `depth` (0.5, 1, 2) × the capacity, cumulative over depths: the hits a cache 1.5, 2 or 3 times as large would have had. Every cache the plan sizes keeps the ring, all but the solid-image memo |
| `*_cache_fills_total` | counter | — | Fills that produced a value: a missed entry computed, read or fetched until inserted (#1314). Failed fills and requests waiting for another's fill are not counted |
| `*_cache_fill_seconds_total` | counter | — | The time those fills took. `rate(…_fill_seconds_total) / rate(…_fills_total)` is the cache's miss cost |

**Memory outside caches** (estimates computed when the store changes, except where exact):

| Metric | Type | Labels | Description |
|--------|------|--------|-------------|
| `grib_unstructured_grid_bytes` | gauge | collection | Tables that place the cells of a GRIB source's unstructured grids, 20 B per node served |
| `bufr_store_bytes` | gauge | collection | Estimated heap of the BUFR report store: stations and report rows |
| `bufr_snapshot_bytes` | gauge | collection | Estimated heap of the BUFR store's metadata snapshot |
| `bufr_deletion_index_entries` | gauge | collection | WIS2 mode: data_ids whose rows the BUFR deletion index remembers, at most 200 000 |
| `bufr_deletion_index_bytes` | gauge | collection | WIS2 mode: estimated heap of the deletion index and of the deletions remembered to keep a late document out |
| `wis2_dedup_entries` | gauge | collection | data_ids a WIS2 subscription's duplicate filter remembers, at most 200 000 |
| `wis2_dedup_bytes` | gauge | collection | Estimated heap of the duplicate filter |
| `cap_alert_bytes` | gauge | collection, part | Estimated heap of a CAP collection: `accumulator` (WIS2 mode), `catalog`, `geocode` (with `geocode_geometry`) |
| `nowcast_frame_bytes` | gauge | collection | Bytes of the frames a nowcast collection holds, exact: its retained generations and the forecasts waiting to be scored at fixed leads |
| `pvol_catalog_bytes` | gauge | collection | Estimated heap of a PVOL source's catalog of parsed volume metadata, and of what its scans remember of the volumes they leave out |
| `netcdf_open_file_bytes` | gauge | collection | Estimated heap of a NetCDF collection's open file handles, modelled per file |
| `process_start_time_seconds` | gauge | — | Start time of the process since the Unix epoch |

**Memory plan** (one series per entry of [`/admin/cache-plan`](#memory-and-caches)):

| Metric | Type | Labels | Description |
|--------|------|--------|-------------|
| `cache_size_source` | gauge | cache, collection, source | 1 for each cache and admission budget; `cache` is its `/metrics` family, `collection` empty for a process-wide one, `source` where its size came from, `plan:auto` while the memory plan's size applies |
| `memory_capacity_total_bytes` | gauge | kind | Capacity of every cache (`cache`) or admission budget (`budget`), summed: configured, or the plan's in `auto` mode |
| `cache_demand_bytes` | gauge | cache, collection | What a cache must hold for its collections' data, as their engines compute it; `collection` empty for a process-wide cache, whose demand sums its collections'. The PVOL pixel cache's is a floor |
| `cache_demand_ratio` | gauge | cache, collection | `cache_demand_bytes` over the cache's capacity, configured or, in `auto` mode, the plan's: above 1 the cache is below its demand. No series for a disabled cache |
| `cache_planned_bytes` | gauge | cache, collection | The size the [memory plan](#memory-memory) gives each cache and admission budget, labelled as `cache_size_source` is. In `[memory] mode = "auto"` an entry no setting pins takes it, a warm cache at most a quarter smaller per reload; in `report` mode the configured size is unchanged |
| `memory_plan_total_bytes` | gauge | — | The memory the plan fits every cache and budget into: `[memory] total_mb`, else 80 % of a cgroup limit, else the smaller of half of `MemTotal` and 80 % of `MemAvailable` at boot; 0 when unknown |
| `memory_plan_pool_bytes` | gauge | — | What the caches share of the total after the reserves |
| `memory_plan_shortfall_bytes` | gauge | — | How much more memory the plan needs with its pins kept and every other cache and budget at its floor; 0 when it fits |
| `cache_plan_changes_total` | counter | cache | Size changes of each cache and admission budget: the memory plan's at boot and on reload in `auto` mode, its re-plan tick's, the pressure valve's, a `[memory.caches]` key's, report mode giving a size back. Each is logged with its reason |
| `cache_elastic_moves_total` | counter | cache, role, mode | [Elastic memory](#memory-memory)'s moves (#1314): `role` `borrow`, `lend`, `reclaim`, `repay`, `prewarmed`, `return`, `decay` or the valve's `give_back`; `mode` `report` (proposed, a recurring move once) or `applied` (each). Only in `[memory] mode = "auto"` |
| `cache_elastic_proposed_bytes` | gauge | cache, role | The bytes the last re-plan tick's elastic moves took or would take from (`lend`, `repay`, `prewarmed`, `decay`) or give to (`borrow`, `reclaim`, `return`) each cache; none with `[memory] elastic = "off"` |
| `cache_elastic_offset_bytes` | gauge | cache, role | What each cache's loans in elastic memory's ledger add up to, summed over its collections: `borrowed` above its grant, `lent` below it; its offset is the one less the other. None outside `[memory] elastic = "apply"` |
| `memory_pressure_actions_total` | counter | action | The memory pressure valve's actions: `relieve` (resident above the total for a minute took back what elastic memory lent and, unless that covered it, lowered the flexible caches), `purge` (every arena's dirty pages purged), `restore` (a tick raised the lowered caches toward the plan). With `total_mb` or a cgroup limit only |
| `memory_plan_unapplied_bytes` | gauge | — | In `[memory] mode = "auto"`, the capacity above the plan that applying it could not take away yet: warm caches giving up a quarter of what they hold per reload, shrinks that stop in place. The plan counts it, its shortfall what does not fit; 0 in `report` mode |

**Render & storage:**

| Metric | Type | Labels | Description |
|--------|------|--------|-------------|
| `render_semaphore_available` | gauge | — | Available render permits |
| `render_budget_available_bytes` | gauge | — | Available transient render memory estimate |
| `render_budget_total_bytes` | gauge | — | Configured transient render memory budget |
| `render_budget_reserved_peak_bytes` | gauge | — | Most transient render memory reserved at once since the previous scrape; every admission budget has its `<budget>_reserved_peak_bytes` next to `<budget>_reserved_bytes` (`geotiff_decode`, `zarr_read`, `netcdf_read`, `pvol_read`, `satellite_read`, `station_grid_compute`, `edr_response`, `features_response`) |
| `render_budget_rejected_total` | counter | reason | Requests rejected at memory admission: `oversize` at once, `deadline` after an expired memory wait |
| `tiles3d_queue_depth` / `tiles3d_queue_capacity` | gauge | — | Cold 3D Tiles contents waiting for a content slot, and the most that may: three per slot, at least 24. They are not in `render_queue_depth` |
| `tiles3d_queue_rejected_total` | counter | — | 3D Tiles contents answered 503 at once because that queue was full |
| `render_deadline_exceeded_total` | counter | stage | Render deadline expiries: `queue` waiting for memory or a slot, `render` after admission |
| `render_phase_seconds` | histogram | api, phase | Served WMS/Maps/Tiles render time per phase, for the renders that ran it: `queue` (admission), `engine` (source read and reprojection), `colorize` (values to pixels: colormap, composite or contour lines), `assemble` (WMS: pixels copied out of meta-tiles, layers drawn over each other), `palette` (PNG: background and palette scan), `encode` (the image encoder) |
| `render_image_seconds` | histogram | phase, format, megapixels | The phases `colorize`, `assemble`, `palette` and `encode` of renders that encoded an image, by `format` (`png8`, `png_rgba` for a PNG with more than 256 colours, `jpeg`, `webp`) and output size in megapixels (`0-0.3`, `0.3-1`, `1-2.5`, `2.5-5`, `5+`) |
| `wms_view_tiles` | histogram | source | Meta-tiles covering one served meta-tiled WMS view, over all its layers: `cached`, `colorized` (rendered for this view) or `empty` (rendered, all nodata) |
| `render_semaphore_total` | gauge | — | Total render permits (`[server] render_concurrency`, default 2× CPU cores, min 8) |
| `storage_bytes_read_total` | counter | collection, engine_type | Bytes read from remote storage by a GeoTIFF, GRIB, ODIM composite (`odim`) or polar-volume (`odim-volume`, by the source's id) collection |
| `zarr_icechunk_storage_requests_total` | counter | collection | Storage requests an Icechunk repository issued: each part of a ranged read, each listing and each Icechunk retry. Retries inside the HTTP client are not counted |
| `zarr_icechunk_storage_read_bytes_total` | counter | collection | Bytes the bodies of an Icechunk repository's storage reads yielded |
| `zarr_icechunk_prefetched_ranges_total` | counter | collection, outcome | Cold inner chunks a query planned to fetch together ahead of its decodes, each counted once: `used`, taken by a decode; `unused`, dropped after 30 s with no decode asking; `skipped`, cached or staged already, or inline or absent; `serial`, refused staging room or half the read budget; `failed`; `expired`, cut off by the request deadline |
| `zarr_icechunk_staged_bytes` | gauge | collection | Bytes of chunk ranges an Icechunk collection fetched ahead that no decode has taken yet, held outside the payload cache; at most one payload-cache shard |
| `zarr_icechunk_preloads_stopped_total` | counter | collection | Catalog builds that published before loading every manifest and shard index ahead, at the preload's 30-second bound |

**Polar-volume sources** (per `odim-volume` source, by the source's id; its radar sites' data ages are under Collections & health):

| Metric | Type | Labels | Description |
|--------|------|--------|-------------|
| `pvol_scans_total` | counter | collection, result | Scans of the source, the construction scan included: `ok`, or `failed` when the source could not be listed and the previous catalog is kept |
| `pvol_last_scan_duration_seconds` | gauge | collection | Duration of the latest scan: listing, downloads, parses and the pixel pre-warm |
| `pvol_scan_volumes_total` | counter | collection, outcome | Volumes the scans went through: `cached`, from the parse cache with nothing read; `parsed`; `read_failed`; `parse_failed`. All but `cached` are parse-cache misses, and a failed volume is read again by the next scan. A volume the catalog leaves out (`max_files`, or a time outside `time_window`) is read once and not counted after that, so in steady state misses are the new volumes per poll. A volume with no usable `NOD` never joins the catalog, so it counts as `parsed` on every scan |
| `pvol_catalog_volumes` | gauge | collection | Volumes the catalog holds. The parse cache holds exactly these; their heap is `pvol_catalog_bytes` |
| `pvol_catalog_sites` | gauge | collection | Radar sites the catalog holds |
| `pvol_sites_over_cap` | gauge | collection | Radar sites the last good scan found and left out, past `[odim] max_sites`. Above 0, either raise it or look for stray `NOD`s in the source |

#### Computing cache hit rates

All cache hit/miss metrics are true counters, so you can use PromQL `rate()` directly:

```promql
sum(rate(tile_cache_hits_total[5m]))
  / clamp_min(sum(rate(tile_cache_hits_total[5m])) + sum(rate(tile_cache_misses_total[5m])), 0.0001)
```

Replace `tile_` with `rendered_` or `grid_` for the other two caches. Drop the outer `sum(...)` and add a `by (collection)` clause to get per-collection hit rates for tuning.

### Structured Logging

The server emits one structured log line per HTTP request with the fields needed to diagnose slow queries and correlate them with client-side errors: `request_id`, `method`, `path`, `route`, `api`, `collection`, `query_type`, `query`, `user_agent`, `referer`, `status`, `duration_ms`, `result_size`, and on an error response `error`. `query_type` comes from the matched route, and is `unmatched` for a path no route serves, `mcp` for the MCP endpoint. `query` is the raw query string, cut to 1024 bytes on a character boundary and then ending in `…`. In the human-readable format, free-text fields such as `request_id`, `error`, `query` and `user_agent` are quoted with their control characters escaped.

`user_agent` and `referer` identify where traffic comes from. Both are client-controlled, so each is cut to 256 bytes on a character boundary, and the referer is logged without its query string and fragment, which can carry tokens of the referring page. A request without the header logs an empty string, as `query` does.

The client's address is not logged. [`[server] log_client_network = true`](#server-config-fields) adds `client_network`, the address cut to its network: `203.0.113.0/24` for IPv4, `2001:db8:1::/48` for IPv6. The full address is never written, and there is no setting for it. A network this size can still point at one household or office, so it may count as personal data where you operate: tell your users, and limit how long the logs are kept.

Two log formats are supported, selected via the `LOG_FORMAT` environment variable:

| `LOG_FORMAT` | Output | When to use |
|--------------|--------|-------------|
| _unset_ or `pretty` | Human-readable ANSI | Local development |
| `json` | Newline-delimited JSON, one object per event | Production — directly ingestable by Loki / Alloy / Promtail without regex parse stages |

Log level is controlled via the standard `RUST_LOG` env var (default `info`), e.g. `RUST_LOG=server=debug,engine_geotiff=warn`.

object_store's retry lines (target `object_store::client::retry`) run inside a `storage` span naming the `collection`, the `store` (an HTTP host or an S3 endpoint host and bucket, never credentials or a query string) and the object `path`; see [ds-storage](crates/storage/README.md#the-storage-span).

#### Correlation IDs

Every request is assigned a correlation ID:

- If the client sends an `X-Request-ID` header with a safe value (printable ASCII, ≤128 chars, no CRLF), it is reused.
- Otherwise the server generates a fresh UUIDv4.
- The ID is echoed back in the response `X-Request-ID` header so the client can log it.
- The ID appears as `request_id` on every log event emitted during the request and inside a dedicated `http_request` tracing span.

This lets you jump from a failed client request, to the exact server log line, to every downstream log written while that request was being handled.

### Observability Stack

The repo ships a batteries-included observability stack for local development and smoke testing at `compose.yaml`. It uses **Docker Hardened Images** (free Community tier, non-FIPS) for every sidecar so the stack matches a realistic production profile: distroless, non-root, shell-less, CVE-scanned.

Services:

| Service | Image | Port | Purpose |
|---------|-------|------|---------|
| `meteocore` | built from `./Dockerfile` | 8000 | The server, `LOG_FORMAT=json` |
| `prometheus` | `dhi.io/prometheus:3.11` | 9090 | Scrapes `/metrics` every 15s and evaluates the [alert rules](#alerting) |
| `loki` | `dhi.io/loki:3.6` | 3100 | Stores structured log events |
| `alloy` | `dhi.io/alloy:1.15` | 12345 | Tails meteocore stdout, parses JSON, pushes to Loki |
| `grafana` | `dhi.io/grafana:13.1` | 3000 | Auto-provisioned dashboard + both datasources; the dashboard needs Grafana 13 or newer |

First-time setup (DHI Community images require authentication):

```bash
docker login dhi.io           # free Docker account
docker compose up -d
open http://localhost:3000    # Grafana (anonymous admin for local dev)
```

All published host ports bind to `127.0.0.1`; other containers use the internal
Compose network. The stack is for local development, not a production manifest.
Alloy retains access to the Docker API: mounting its socket `:ro` does not make
API operations read-only. Only run this stack with trusted local users.

Tear down including volumes: `docker compose down -v`.

Alloy promotes a bounded set of labels to Loki: `level`, `api`, `query_type`, `status_class` (`2xx` / `4xx` / `5xx`). High-cardinality fields like `collection`, `path`, `request_id`, the raw query string, `user_agent`, `referer` and `client_network` stay in the log body and are queryable via `| json` in LogQL — this keeps Loki's index bounded as the number of collections grows.

The bundled Grafana dashboard at `docker/grafana/dashboards/meteocore-overview.json` is laid out in tabs. **Overview** opens first and stays short: six stats (collections ready, degraded and failed; requests per second; 5xx ratio; p95 latency; render queue; cache hit ratio), each linking to the panel that explains it, over four time series: requests by API, p95 latency by API, errors and shedding, and render pressure. Each other tab answers one kind of question:

| Tab | Sections |
|-----|----------|
| Requests & latency | traffic and errors with the routes table, latency, egress, EDR queries |
| Rendering & caches | render admission and shedding, render latency, the cache table with one card per cache |
| Memory & admission | process memory, admission budgets |
| Storage & sources | freshness and collections by state, remote reads |
| Engines | one sub-tab per engine: radar, nowcast, gridded sources, satellite, station grids, PostGIS, WIS2 ingest |
| Logs | request rate by `(api, query_type)`, error rate by `status_class` and requests by collection from Loki; streams of warnings & errors, 4xx/5xx responses and live requests |

Sections inside a tab are rows that stay open, so nothing needs expanding while scrolling; panels load as they scroll into view. Variables pick the Prometheus job, collections, APIs and caches, and the two datasource pickers sit in the dashboard controls menu. Every `<name>_cache_*` family the server exposes gets a row in the cache table and a repeated hit-ratio/fill/miss card without a dashboard change. Restarts, failed scrapes and collection reloads are annotations, toggled from the controls menu. Links between panels carry the target tab (`dtab=`), so they open on the right tab.

The file is a `dashboard.grafana.app/v2` resource, the dynamic-dashboard schema that Grafana 13 provisions with default feature toggles; Grafana 12 cannot load it, which is why the stack pins `dhi.io/grafana:13.1`. The file provider in `docker/grafana/provisioning/dashboards/` reads it as it is, the dashboard keeps the uid `meteocore-overview`, so bookmarks still open it, and all panels work with the Prometheus and Loki datasources that are auto-provisioned from `docker/grafana/provisioning/`.

CI keeps the dashboard and the server in step with `python3 scripts/check_grafana_dashboard.py`, which needs only the standard library. It reads every metric family the server registers from the Rust sources and fails when a family is not queried by any panel, or when a panel queries a metric that is not a family. It also fails on structural mistakes: a file that is not a v2 resource with tabs at the top, a panel placed twice or not at all, a reference to a panel that does not exist, overlapping or off-grid panels, collapsed rows, hard-coded datasources or hosts, undefined variables, panels without a title, description or unit, links to panels or tabs that do not exist, a rate or arithmetic over a selector of several metric names, which Prometheus rejects once two of them share their labels. It validates the spec against Grafana's own schema, `scripts/grafana/dashboard_v2_spec.cue`, vendored unchanged from the Grafana 13.1.8 release: required fields, enum values and layout kinds, and fields the schema does not have. Grafana's provisioning does not validate the file and drops unknown fields silently, so without this check such a mistake would only show up as a broken panel in the browser. Each problem is one line naming the dashboard and panel, or the Rust source line of the family, and what is wrong. A family added to the server therefore needs its panel in the same PR. Cache families are the exception: a new `<name>_cache_*` set is picked up by the cache table and cards without one. The script's tests are in `scripts/tests/`, run with `python3 -m unittest discover -s scripts/tests`.

Privileged GitHub workflows pin actions to commit SHAs, updated by Dependabot.
Claude comment triggers require an owner, member or collaborator, and on a
pull request also a branch in this repository, as automatic reviews do. Fork
PRs still run normal CI without the review credential.

> Production note: the compose stack is intended for local dev. It uses anonymous admin Grafana, filesystem-backed Loki, no retention beyond 7 days, and runs Alloy as root so it can tail the Docker socket. Do not deploy it as-is.

### Alerting

`docker/prometheus/rules/meteocore.yml` holds Prometheus alert rules for the cases a dashboard only shows when someone looks: a source that stops publishing, changes its layout or throttles the server, render failures hidden behind HTTP 200, shed requests and memory growth. The compose stack loads them (`rule_files` in `docker/prometheus.yml`) and shows them on Prometheus's Alerts page, http://localhost:9090/alerts; the Helm chart ships the same rules as a PrometheusRule with `prometheusRule.enabled` (see [its README](charts/meteocore/README.md#monitoring)). Who is told, and how, is Alertmanager routing, which depends on the deployment and is not shipped.

| Alert | Fires when | For | Severity |
|-------|------------|-----|----------|
| `MeteoCoreDown` | the scrape fails: `up == 0` | 2m | critical |
| `CollectionStale` | `collection_data_age_seconds` is at least the lower quartile of `collection_expected_delay_seconds` over the past day, merged across instances, + 3 × `collection_expected_interval_seconds`, and at least that delay + the interval + 15 min; not for radar sites | 10m | warning |
| `CollectionEmpty` | `collection_has_data == 0`: the collection never loaded data, or all of it aged out; not for radar sites | 15m | warning |
| `CollectionsFailed` | `collections_failed > 0` | 5m | warning |
| `CollectionsLoading` | `collections_loading > 0`: a collection is still loading after start; its source is slow or unreachable (a boot that never ends no longer stops the server answering, so `MeteoCoreDown` stays quiet) | 15m | warning |
| `PollLoopPanicking` | `poll_loop_panics_total` rose within the hour: a collection's background polling panicked, usually on an input file; it is started again, but falls behind if the file stays | — | warning |
| `HighServerErrorRate` | 5xx responses above 5 % of an API's requests, per API (routes without an API, such as `/health`, are left out) | 10m | warning |
| `WmsErrorTiles` | server-class error tiles above 5 % of a collection's GetMap responses: `wms_error_tiles_total` with `reason` `storage` or `internal`, over every error tile plus `render_duration_seconds_count{api="wms"}`. Tiles with `not_found` or `invalid_request`, mostly a client's request, count only as GetMaps served; `WmsRefusedTiles` counts them | 10m | warning |
| `WmsRefusedTiles` | client-reason error tiles, `reason` `not_found` or `invalid_request`, above 50 % of a collection's GetMap responses, counted as `WmsErrorTiles` counts them but over 30 minutes, and at least one such tile a minute. A client's own bad request draws these tiles, but so does a data fault an engine reports with a client class, such as a COG that lost its overviews, whose zoomed-out views are over the GeoTIFF source pixel cap (#1506). The share, the minimum and the hour keep one client's bad requests from firing it | 1h | warning |
| `RequestsShed` | admission rejections and deadline expiries (`render_queue_rejected_total`, `tiles3d_queue_rejected_total`, `render_budget_rejected_total{reason="oversize"}`, `render_deadline_exceeded_total` and each read or response budget's `*_rejected_total`) above 1 % of requests | 10m | warning |
| `UpstreamThrottled` | `storage_host_throttled_total` rising: a remote host answers 429, or an S3 bucket 503 SlowDown | 15m | info |
| `MemoryHigh` | `process_resident_memory_bytes` above the memory plan's total, `memory_plan_total_bytes` (#1312); no series, and so quiet, on a server without that gauge | 15m | warning |

The freshness alert needs no per-feed threshold: each collection's expected interval and delivery delay are measured on the timeline its data age is, so a 5-minute radar composite is stale at 20 minutes and a model with four runs a day only after 18 hours, while a 6-hourly model 5 hours after its last run is not. The data age includes the delay with which a feed is published: a geostationary full-disk scan every 10 minutes delivered about half an hour late is half an hour old when it lands, so the threshold starts from that delay, and the scan is stale from about an hour old. The delay is the median of the newest arrivals the server observed; an outage adds none, so a stopped feed still goes stale. The rule counts the lower quartile of that median over the past day, not its current value, from the series merged across instances: the highest of the instances' medians every 5 minutes, since every pod or replica measures the same feed. The median follows the newest arrivals: each late arrival moves it up one rank, and once half the window is late it reads the late delay, so a feed that falls two hours behind and keeps delivering would teach the alert its new delay and go quiet while behind, and a slow creep would never alert. The day's lower quartile keeps such a feed alerting for about 18 hours, until three quarters of the day have seen the new delay, and keeps a backlog trickling in after an outage from loosening the threshold for the next stop. The day's minimum would do that too, but a few hours of unusually prompt deliveries would then make the whole next day stricter; the lower quartile ignores a spell shorter than about 6 hours. It also carries the delay across a restart: the gauge has no series until the first arrival after the server starts, but the day's history is still there, whether the restarted server keeps its `instance` label, as under the compose stack, or comes back under a new one, as a Kubernetes pod does. Because the history is merged, a pod that restarts while its feed is behind does not learn the late delay from its own short history either. With no delay series in the day the rule counts no delay, as it does for data that arrives ahead of its timestamp, such as a forecast's valid times. A collection given `expected_interval` only to quiet the alert for a late feed should drop it: the delay now covers that, and the override misstates the feed's cadence on the dashboard. The 15 minutes keep a feed every minute from being stale after three. A collection with a single timestep or run has no measured interval and never goes stale; give it `expected_interval` in its config, as an irregular feed would need too. A collection serving a fixed archive is stale by this rule: silence the alert for it in Alertmanager. Radar sites of a polar-volume source report a data age, but both freshness alerts leave them out: their series carry `alerting="false"`, which each age, interval and has-data selector excludes, and they have no delivery delay. Those radars are run by another service and go down for maintenance, which this server cannot fix; the dashboards still show their age.

The thresholds are starting points. Change them in `docker/prometheus/rules/meteocore.yml`: the number after the comparison, the `for` duration, the `[5m]` rate window. `WmsRefusedTiles` has two numbers: the share after `>` and, after `>=`, the least number of refused tiles a second, `1 / 60`. `MemoryHigh` compares with the server's own planned memory total, `memory_plan_total_bytes` (#1312), so it needs no number here and stays quiet until the server exports that gauge; for a fixed threshold, replace `memory_plan_total_bytes{job="meteocore"}` with a number of bytes. Every selector names `job="meteocore"`, the compose stack's scrape job; under another job name, replace it throughout (the chart does this itself). Run the rules' unit tests after a change; each alert has one that fires and one that stays quiet, and CI runs both commands:

```bash
promtool check rules docker/prometheus/rules/meteocore.yml
promtool test rules docker/prometheus/rules/meteocore.test.yml
```

The dashboard shows the expected interval and delay next to the data age (Storage & sources → Freshness: Data age vs expected interval, Data age over stale threshold, Delivery delay by collection) and the error tiles with the two alerts' shares (Requests & latency → Traffic & errors: WMS error tiles, WMS server error-tile ratio by collection, WMS refused-tile ratio by collection).

## Testing

```bash
cargo test                   # Run all tests
cargo test -p api-edr        # CoverageJSON schema validation
cargo test -p api-features   # Features API tests
cargo test -p api-maps       # Maps API tests
cargo test -p api-wms        # WMS tests
cargo test -p ds-core        # Core tests (datetime, bbox, CRS)
cargo test -p engine-csv     # CSV engine tests
cargo test -p engine-geotiff # GeoTIFF engine tests
```

CoverageJSON output is validated against the official [OGC CoverageJSON 1.0 schema](https://schemas.opengis.net/covjson/1.0/coveragejson.json) stored in `schemas/coveragejson.json`.

Common discovery JSON is validated against the [vendored OGC API Common Part 2
and Part 4 bundles](schemas/README.md) by `cargo test -p server --test common_discovery`.
The same suite checks filtering, paging and navigation behavior across the API
adapters; schema validation alone does not establish full OGC conformance.

### Code security scanning

[CodeQL](.github/workflows/codeql.yml) scans Rust, GitHub Actions,
JavaScript/TypeScript, and Python with the `security-extended` query suite on
pull requests to `main`, pushes to `main`, and weekly. It also supports manual
runs from the Actions tab. Results appear in
[Security → Code scanning](https://github.com/mrauhala/meteocore/security/code-scanning)
and on pull requests.

To report a vulnerability, see [SECURITY.md](SECURITY.md): reports go
through GitHub's private vulnerability reporting, never a public issue.

Rust uses CodeQL's `none` build mode; the extractor handles build scripts and
procedural macros and enables all Cargo features by default, including
`engine-zarr/icechunk`. Review extraction warnings as well as alerts, since
dependency or macro failures can reduce analysis coverage. Triage the initial
baseline before adding CodeQL to required merge checks. The existing RustSec
`cargo audit` job continues to check dependency advisories.

## Known Limitations

- CSV/GeoJSON data loaded into memory at startup; GeoTIFF reads tiles on demand
- CSV EDR supports `locations`, `area` and `radius`; arbitrary `position` queries are not supported. See the [EDR query-type matrix](crates/api-edr/README.md#per-engine-query-type-matrix).
- GeoJSON engine implements `FeatureEngine` only (not EDR or WMS)
- GeoTIFF engine implements `EdrEngine` + `MapEngine` only (not Features)
- GeoTIFF: one band per collection; strip-based TIFFs not supported
- WMS: one `LAYERS` value per request; no external SLD/SE styling. Local SLD ColorMap palette import is supported. GetFeatureInfo answers layers whose engine answers EDR position queries, their RGB composites, and the CAP, ODIM `CELLS` and PostGIS lightning layers, which pick the features drawn at the pixel; station symbol and nowcast layers are not queryable.
- Raster sampling is engine-specific: GRIB, QueryData and Zarr use bilinear sampling; GeoTIFF, nowcast and station grids use nearest-neighbor. WMS meta-tile assembly uses nearest-neighbor to preserve discrete palettes; there is no request-level resampling selector.
- STAC metadata discovery retries transport failures and server errors up to three times with backoff; it does not use conditional HTTP caching (ETag/Last-Modified).
- Tiles: WebMercatorQuad and WorldCRS84Quad only; fixed 256x256 raster tiles; MVT is supported via `?f=mvt` for `FeatureEngine`-backed collections
- GRIB: regular lat/lon grids only, GRIB2 only, requires index sidecar files. Wgrib2 accumulation/average fields over windows of whole hours or days use keys qualified by the duration in hours (e.g. `APCP_acc_6h`, `DSWRF_avg_6h`, `APCP_acc_384h`) at the window end; source units are preserved without division by duration. ECMWF JSON sidecars retain their existing naming and semantics.
- QueryData: `.sqd` files, plain or compressed as `.sqd.gz` or `.sqd.bz2`; EDR supports position, area, radius and trajectory; a collection serves one vertical level, the first or the one `level` names (no vertical dimension). Retains up to `max_runs` (default 4) most-recent files as model runs.
- Zarr: geographic (WGS84 lat/lon) grids only; EDR supports position, area and radius. Forecast stores expose runs as EDR instances and WMS `DIM_REFERENCE_TIME`, defaulting to the latest run. Native 0–360° longitude axes are not normalized; STAC per-item-CRS and kerchunk modes are not implemented.
- Zarr/Icechunk: requires the `icechunk` build feature, anonymous (public) S3 only; branch snapshots refresh on poll, explicit snapshot IDs remain pinned
- 3D Tiles: only `odim-volume` collections support `VolumeEngine`; voxel representation (`EXT_primitive_voxels`) requires CesiumJS ≥ 1.142 and is a CesiumGS draft extension (not in the Khronos registry); voxel octree/time-dynamic voxels are follow-ups; the 3D Tiles API has no `reference_time` parameter yet (model-run pinning; `datetime` selects valid time only)

## Tech Stack

- **Rust** with axum + tokio async runtime
- **chrono** for datetime handling
- **serde** + serde_json for serialization
- **tower-http** for CORS
- **thiserror** for error types
- **quick_cache** for LRU caching
- **rstar** for R-tree spatial indexing
- **quick-xml** for WMS XML output
- **png** for image encoding
- **libaec-sys** for GRIB CCSDS/AEC decompression
- **memmap2** for memory-mapped QueryData file access
- **zarrs** for Zarr V2/V3 array reading and codecs (with optional **icechunk** for versioned repositories)
- **CesiumJS** for the 3D Tiles viewer SPA, whose page (bundled via `include_str!`) loads it from cesium.com under a CSP that allows only that release

## License

MeteoCore is licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT License ([LICENSE-MIT](LICENSE-MIT))

at your option (SPDX `MIT OR Apache-2.0`).

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in MeteoCore by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.

### Third-party software

The server is built from third-party software under its own licences. Every
release archive and the Docker image (in `/usr/share/doc/meteocore/`) carry
`THIRD-PARTY-NOTICES.txt`. It is generated at build time from `Cargo.lock` by
[cargo-about](https://github.com/EmbarkStudios/cargo-about) (`about.toml`,
`scripts/third_party_notices.sh`), never committed, and lists:

1. every Rust crate compiled into the server, with its licence text;
2. the C libraries crates compile from bundled sources: AWS-LC, C-Blosc,
   jemalloc, libaec, libwebp, LZ4, Snappy, zlib and Zstandard;
3. the crates' `NOTICE` files;
4. the components vendored in this repository:

| Component | Location | Licence |
|---|---|---|
| ds-bufr, a BUFR decoder derived from [tinybufr](https://github.com/ciscorn/tinybufr) 0.1.3 | `crates/ds-bufr` | MIT OR Apache-2.0 (`LICENSE-MIT.txt`, `LICENSE-APACHE.txt`) |
| [Swagger UI](https://github.com/swagger-api/swagger-ui) 5.33.0, the API documentation pages | `crates/core/assets/swagger-ui-5.33.0` | Apache-2.0, with its `NOTICE`; code bundled into it is listed in `swagger-ui-bundle.js.LICENSE.txt` |
| [MapLibre GL JS](https://github.com/maplibre/maplibre-gl-js) 5.24.0, the `/preview` maps | `crates/server/preview/vendor` | BSD-3-Clause (`LICENSE-maplibre-gl.txt`) |
| [Natural Earth](https://www.naturalearthdata.com/) 1:110m country outlines | `crates/server/preview/vendor/workbench-land.json` | Public domain (`LICENSE-workbench-land.txt`) |
| [ColorBrewer](https://colorbrewer2.org/) RdBu colour scheme, the built-in `diverging` palette | `crates/render/src/palette.rs` | Apache-2.0 (`third-party/colorbrewer.txt`) |

To generate the notices locally, install cargo-about 0.9.2
(`cargo install --locked cargo-about --version 0.9.2 --features cli`) and run
`scripts/third_party_notices.sh THIRD-PARTY-NOTICES.txt`.

This software is based in part on the work of the Independent JPEG Group. JPEG
map output uses the `jpeg-encoder` crate, whose IJG licence asks for that
acknowledgement.

CI enforces the dependency licence policy: `cargo deny check licenses` fails
when a dependency's licence is not on the permissive allow-list in
`deny.toml`.

The schema files under `schemas/` are test fixtures and are not compiled into
the server. The licences of the datasets a deployment serves are separate:
each collection declares its own in `[collections.license]`.
