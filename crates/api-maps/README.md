# api-maps

OGC API - Maps 1.0 for MeteoCore: renders a collection's raster data as a PNG,
JPEG or WebP map for the area, size, CRS and time a client asks for.

## What it solves

Raster engines keep gridded data in their own projections, time axes and
parameters, but a web client wants one picture. This crate turns an OGC API -
Maps request into one `MapEngine` read, colours it with the collection's style
and returns the image with the headers the standard requires. It knows no
engine type: it looks up the `MapEngine` by the collection id in the URL.

## How it works

- `router(state)` serves `/maps`; `MapsBlock` adds the same map routes to the
  [shared OGC API root](../api-common/README.md#shared-ogc-api-root). Both
  read one `MapsState` behind an `ArcSwap`, which a reload swaps.
- `params.rs` validates the request and resolves its frame: output CRS, area
  and pixel size (CRS and scale math in `api_common::map_frame`, shared with
  map tiles). An unknown query parameter, a cache-buster such as `_`
  included, is a 400 naming the accepted ones.
- The engine resolves the time step and model run it will render before the
  cache key is built, so a cached image is keyed on what it shows. The
  rendered-image cache is shared with WMS and Tiles; the ETag hashes the
  image bytes, and a matching `If-None-Match` gets a 304.
- On a miss, `ds-executor` admits the render (a render slot and an
  output-memory reservation, within a deadline). A blocking worker then calls
  `get_raster_tile` (or `get_raster_tiles` for an RGB composite), colours,
  paints the background (`ds_render::encode_map`) and encodes with
  `ds-render`.
- A view with no data returns an empty image in the requested format, its
  background (transparent by default, white in JPEG), with `x-cache: EMPTY`.

## Endpoints

Paths are relative to `/maps`. The shared root serves the map, style and
legend routes too; api-common builds its other resources from this crate's
collection fields, links, conformance classes and OpenAPI paths. The shared
root's legend route also answers a raster collection only Tiles draws
(`tiles` but not `maps` in its `apis`), from Tiles' engine and styles
(`MapsBlock::with_style_fallback`, #792); its style list and maps do not.

| Path | Returns |
|---|---|
| `/` | Landing page (JSON or HTML) |
| `/api`, `/api/docs` | OpenAPI 3.0 definition (any parameter but `f` is a 400), Swagger UI |
| `/conformance` | Conformance classes (JSON or HTML) |
| `/collections` | Collections with a map engine (JSON or HTML) |
| `/collections/{id}` | Collection description (JSON or HTML) |
| `/collections/{id}/map` | Map in the `default` style |
| `/collections/{id}/styles` | Style list (JSON only; `f=html` or any parameter but `f` is a 400) |
| `/collections/{id}/styles/{styleId}/map` | Map in a named style |
| `/collections/{id}/styles/{styleId}/legend` | Legend, JSON (default) or PNG |

Metadata routes choose JSON or HTML from `f=json|html` or the `Accept` header
and answer with `Vary: Accept`. Collection search and paging come from
api-common; the HTML pages are its
[workbench](../api-common/README.md#html-api-workbench).

A collection description carries `dataType: "map"`, `crs` (the five output
CRSs), `styles` with map and legend links, `extent`, `storageCrs` when the
native CRS has an OGC URI, and `parameter_names` on a multi-parameter
collection. The extent describes the native grid
([api-common](../api-common/README.md#native-grid)):
- `storageCrsBbox` and a `grid` in the `storageCrs` when the source states
  that code;
- the `meteocore:nativeGrid` member for any grid that is not lat/lon.

A collection that keeps model runs adds the `reference_time` dimension to its
extent, a Common Part 2 additional dimension: `interval` (first and last
run), `description`, `definition`
`https://vocab.nerc.ac.uk/standard_name/forecast_reference_time/` and
`grid.coordinates` listing every run as its EDR instance id. The schema
allows one of `definition`, `trs` and `vrs`, so there is no `trs`. Past 500
runs (an archive) the runs are not listed: equally spaced ones are a regular
`grid`, others have none, and EDR `/instances` pages them. The per-API service adds a `tilesets-map` link to
`/tiles/collections/{id}/tiles` when the Tiles service renders the collection.

`/conformance` lists the OGC API - Common classes and these OGC API - Maps
1.0 classes: `core`, `collection-map`, `styled-map`, `background`,
`spatial-subsetting`, `scaling`, `datetime`, `crs`, `png`, `jpeg`. Map
Tilesets is declared at the shared root by api-tiles, which serves those
tiles, with the Scaling and Background parameters.

## Map parameters

| Parameter | Meaning |
|---|---|
| `bbox`, `bbox-crs` | Area: four values in the CRS's axis order. West greater than east crosses the antimeridian. |
| `subset`, `subset-crs` | Area by axis, e.g. `Lon(19:32),Lat(59:70)`, or `E`/`N` in a projected CRS. `*` or a left-out axis keeps the extent. Also `time(…)`, and `reference_time(…)` on a collection with model runs. |
| `center`, `center-crs` | Area around a point, at the native resolution there (see below) or `scale-denominator`. |
| `width`, `height` | Output size in pixels (see below). |
| `scale-denominator` | One pixel spans scale × 0.28 mm on the ground at the map centre. |
| `crs` | Output CRS: `CRS:84`, `EPSG:4326`, `EPSG:3857`, `EPSG:3067`, `EPSG:3035`, as code, URI or safe CURIE. Default: the `storageCrs` if it is one of these, else CRS84. |
| `datetime` | An instant or an interval (`a/b`, `../b`, `a/..`). |
| `f` | `image/png` (default; 8-bit indexed at up to 256 colours, else RGBA), `image/jpeg` or `image/webp`. |
| `quality` | 1–100 for JPEG (default 85) and WebP (100 is lossless; default `[wms] webp_quality`, else lossless). A 400 with PNG. |
| `parameter-name` | A parameter or RGB composite from `parameter_names`. An unknown name is a 400 listing the valid ones; a collection without a parameter list ignores it. |
| `elevation` | One vertical level: a value between levels draws the nearest level the engine can draw, midway the one nearer the ground, and shares that level's cached map; such a map is not `immutable` (#1477). Without it, the engine's default level. A 400 on a collection without a vertical dimension. |
| `bgcolor` | Background colour: `0xRRGGBB`, `#RRGGBB` or a W3C web colour name, any case. Default white. |
| `transparent` | `true` or `false`, any case. Default `true` without `bgcolor`, else `false`. |
| `void-color`, `void-transparent` | The same for the parts of the map outside its CRS. Default `bgcolor` and `transparent`. |

- **Area.** At most one of `bbox`, a spatial `subset` and `center`. Without
  any, the map covers the collection's extent; a collection with no extent yet
  is a 404.
- **Size.** Over an area, an omitted `width` or `height` keeps pixels square,
  and with both omitted the longer side is 1024. `scale-denominator` over an
  area derives the size instead, and is a 400 with `width` or `height`. With
  `center`, or `scale-denominator` and no area, the size sets the extent; an
  omitted side takes the other's value, else 1024. Every size, given or
  derived, is capped at 8000 a side and 64 000 000 pixels.
- **Native resolution.** A `center` map without `scale-denominator` spans
  one native cell a pixel. In the storage CRS (or CRS84 and EPSG:4326, one
  plane) that is the extent over the grid. In another CRS it is the cell of
  the native grid at `center`, its corners projected once (#962): a pixel
  is the distance along its axis that crosses one cell, so x and y can
  differ, and a 0.01° lat/lon cell at 60°N is 1113 m wide and 2226 m tall
  in EPSG:3857. A centre outside the grid takes the grid's cell size there.
  Where the cell has no drawing in the output CRS (past a pole, past Web
  Mercator's ±85.05° square world, outside EPSG:3067's or EPSG:3035's area)
  or the collection reports no native grid, the extent over the grid is
  used, an average right at no single point.
- **Time.** `datetime` or `subset=time(…)`, not both. The engine snaps an
  instant to one of its time steps (a parameter's own axis when it has one).
  An interval renders the latest step inside it, with a model run named or
  without, and is a 404 when it holds none, or when the step drawn for it
  lies outside it (a derived parameter whose inputs have different
  steps). Without a time, the engine's default time is used, else the latest.
- **Model run.** `subset=reference_time("2026-10-01T06:00:00Z")` on a
  collection whose extent has a `reference_time` dimension. The value is the
  run's EDR instance id; the compact `20261001T0600Z` ids from before #947
  also work. `reference_time(*)` or no run is the latest run, where the
  engine picks the run for the time: a time the newest run does not cover
  yet comes from an older one. A named run, the latest included, is drawn
  exactly, on every engine alike. The time is one of the run's own valid
  times (`MapEngine::run_times`), by default its latest: an instant inside
  the run snaps to one of its steps, an interval, a partial date or `*`
  draws the latest step inside it, and an instant outside the run, or an
  interval holding none of its steps, is a 404. So is a run without the
  parameter, with a time or without: a GRIB run without it, or without one
  input of a derived parameter such as a wind speed. WMS
  `DIM_REFERENCE_TIME` draws a run by the same rule, the latest included.
  A run the collection does not have is a 404. An interval of runs is a 400: a map draws one run. On a
  collection without runs the axis is a 400 naming the valid axes. The run
  drawn keys the rendered cache.
- **Background.** Transparent, the map keeps its alpha: areas with no data
  have opacity 0, in the `bgcolor`'s colour when one is given. Opaque, the
  map is composited onto `bgcolor`: areas with no data take it, and
  semi-transparent colours blend onto it. JPEG has no alpha and is always
  opaque. The void is the rows of a CRS84 or EPSG:4326 map past a pole, and
  what lies past EPSG:3067's or EPSG:3035's projection area; an engine
  draws nothing there. Only when `void-color` or `void-transparent` set it
  apart does the render map those pixels, a bisection per row
  (`OutputCrs::earth_columns`). The background keys the rendered cache, so
  an opaque and a transparent map of one view never share an entry.
- **Headers.** `Content-Crs`, `Content-Bbox` (the rendered corners in the
  CRS's axis order), `Content-Datetime` (the instant rendered, on collections
  with a time axis), `ETag` and `x-cache` (`HIT`, `MISS` or `EMPTY`).
  `Cache-Control` is `public, max-age=86400, immutable` for an instant the
  engine draws exactly, from an engine without model runs or from the run
  the request names, on content it never revises in place, and
  `public, max-age=60, must-revalidate` otherwise: no time, an interval even
  when closed, an instant snapped to another time step, whose URL draws
  another frame once one lands or the window slides, or an instant of an
  engine that keeps model runs (GRIB, QueryData, Zarr and NetCDF forecasts,
  nowcast generations) with no run named, or `*`: a newer run re-covers the
  instant. GRIB frames always revalidate, since a late file can change the
  message a frame draws. A PostGIS lightning frame is
  revised until an hour before the newest strike. Instants are compared,
  not their text, so a step written with an offset is exact. The header is
  each request's own: a snapped and an exact request share the step's cached
  image.

## Styles and legends

Styles are the collection's `[wms]` styles, the same ones WMS and Tiles serve:
`default` plus every named style. With `parameter-name`, the style comes from
that parameter's own layer when one is configured; without it, on a
multi-parameter collection, from the default parameter's layer. An RGB
composite has only the `default` style; any other style is a 404.

The style lists (`…/styles` and the collection's `styles`) name the
collection's own styles first, then those only some parameter layers offer,
such as a parameter's built-in `contours` (#1378), with a `parameters` member
naming those layers and map and legend links carrying `parameter-name` for
the first. A contour style draws its lines (over its fill when it has one),
read a pixel or two past the map's edges so they meet the next map's; its
legend is a line swatch and `every 4 hPa`, and the JSON carries a `contour`
member (`interval`, `base`, `color`, `width`, `fill`, `description`) and,
for lines alone, no stops.

Nothing restricts a style name, so a style link percent-encodes the style
name and the collection id as path segments (#1517): the style `a/b` is
`…/styles/a%2Fb/map`, and its route reads the segment back as `a/b`. A name
of letters, digits, `-`, `.`, `_` and `~` is its own segment.

The legend takes `f` (`json`, the default, or `png`; media types work too) and
`parameter-name`. JSON gives the palette stops, value range and interpolation
for a client to draw its own legend; PNG is a 180 × 300 image. A composite's
legend lists its channels. Legends are cached for a day but not `immutable`,
because palettes reload.

## Errors

Errors are JSON `{"code": …, "description": …}`, or a page if HTML was asked:

| Status | Code | When |
|---|---|---|
| 400 | `BadRequest` | Bad or unknown parameter; engine `InvalidParameter`, `InvalidBbox`, `InvalidDatetime` or `QueryTooLarge` (with its message) |
| 404 | `NotFound` | Unknown collection or style; no time step for the requested time; a `reference_time` the collection does not have; a model run gone before rendering, or anything else the engine reports absent |
| 503 | `ServerBusy` | Render queue full, deadline passed, or an engine budget exhausted; with `Retry-After: 1` |
| 503 | `SourceUnavailable` | The data's object store kept answering 429, 502, 503 or 504 through all of its retries; with `Retry-After: 10`. The description names no upstream; the server logs the error at WARN |
| 500 | `ServerError` | Anything else, with a generic message |

## Configuration

A collection is served when its engine implements `MapEngine` and its `apis`
lists `"maps"`. The engine types that allow it are `geotiff`, `grib`,
`querydata`, `zarr`, `netcdf`, `satellite`, `odim`, `odim-volume`, `cap`,
`nowcast`, `station-grid`, `postgis`, `csv` and `bufr`. A PostGIS events
table draws as an age-coloured layer; a CSV, BUFR or PostGIS station
collection draws one layer per parameter, a marker per station coloured by
its value.

```toml
[[collections]]
id = "radar"
title = "Radar reflectivity"     # title and description are required
description = "Radar composite"
engine_type = "geotiff"
apis = ["wms", "maps", "tiles"]
# ... plus the engine's own block, e.g. [collections.geotiff]

[collections.wms]          # styles for WMS, Maps and Tiles
colormap = "radar_dbz"
# webp_quality = 80        # default WebP quality; unset = lossless
```

Every raster example under [`collections.d/`](../../collections.d/) enables
`maps`. [zarr-era5-t2m-local.toml](../../collections.d/zarr-era5-t2m-local.toml)
runs offline on a fixture in `testdata/`. Server-wide settings for Maps:

| Setting | Default | Effect |
|---|---|---|
| `[server] render_concurrency` | 2 × CPUs, min 8 | Render slots shared with WMS, Tiles and 3D Tiles |
| `MC_RENDER_QUEUE_CAPACITY` | 3 × render slots | Renders, legend images included, that may wait for admission; past it a 503 at once |
| `[memory.caches] render_budget` (deprecated: `MC_RENDER_MEMORY_MB`) | 1024 | Output-memory budget: 32 bytes per output pixel, 16 more per extra composite band |
| `MC_RENDER_TIMEOUT_MS` | 3000 | Queue and render deadline |
| `[server] rendered_cache_mb` | 256 | Size of the one rendered-image cache shared by WMS, Maps and Tiles; `0` disables it. Unset, the deprecated `[wms] rendered_cache_mb` sizes it: the largest value among the WMS, Maps and Tiles collections |

## Limits

- A run's own valid times are not in the Maps description, whose time
  axis is the engine's: every run's (GRIB, NetCDF) or the latest run's
  (QueryData, Zarr, nowcast). EDR `/instances/{id}` lists each run's.
- Maps are two-dimensional: a six-value `bbox` or a spatial slice such as
  `Lat(60)` is a 400, and `elevation` selects one level.
- At the default `[memory.caches] render_budget`, a map over 33 554 432 pixels (about
  5793 × 5793) is always a 503. Raise the budget to serve larger maps.

## Testing

```bash
cargo test -p api-maps
cargo test -p server --test common_discovery
cargo test -p server --test satellite_composites --test grib_parameter_times
cargo test -p server --test grib_reference_time
```

The crate's tests drive the router with mock `MapEngine`s (no data files) and
validate `/api` against `schemas/openapi-3.0.json`. `common_discovery` checks
the Common behaviour of `/maps` and the shared root; `satellite_composites`
(`testdata/goes19-abi`), `grib_parameter_times` and `grib_reference_time`
(`testdata/grib-arpege-wind`) render real data through Maps.
