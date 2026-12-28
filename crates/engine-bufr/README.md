# engine-bufr

Serves WMO BUFR surface station reports (SYNOP, SHIP) as OGC API - EDR
station time series, OGC API - Features station points and station symbol
map layers (WMS, Maps, Tiles) (`engine_type = "bufr"`).

## What it solves

Weather services exchange surface observations as BUFR, a table-driven
binary format, published as files or WIS2 Global Broker notifications.
Clients want a station's recent values over HTTP, without a BUFR decoder.
This engine decodes the reports, keeps a sliding time window of them in
memory, and answers EDR and Features queries from that store.

## How it works

- **Source**: exactly one of
  - `data_path`: a local directory or an `s3://` prefix, listed recursively
    every `poll_interval_secs`. Only files not seen before, or whose size or
    modification time changed, are fetched. Hidden files and files in
    hidden folders (a publisher's temporary names) are skipped.
  - `[bufr.wis2]`: a WIS2 Global Broker subscription through `ds-wis2`.
    Most SYNOP notifications carry the BUFR message inline; others are
    downloaded from the notification's link.
- **Decoding** uses [`ds-bufr`](../ds-bufr/README.md). A file may hold
  several messages; one that fails to decode is counted and skipped. A NIL
  bulletin (the text `NIL` alone: the centre has no report to send) is
  counted as `bufr_reports_total{result="nil"}`, not as a decode failure;
  any other payload without BUFR magic is a `not_bufr` failure.
- **Extraction** is by Table B descriptor, not by template, so any SYNOP or
  SHIP template works:
  - station id: the WIGOS id (`001125`–`001128`), else the block and
    station number as `0-20000-0-BBSSS`, else the ship call sign as
    `ship:<callsign>`;
  - report time: the first `004001`–`004006` values;
  - period: `004023`–`004026` set the period that qualifies the elements
    after them (precipitation, extremes, gusts);
  - a repeated element keeps its first non-missing value per period;
  - a subset without a station id, position or time is skipped and counted.
- **Merging**: reports of one station, time and position in one file or
  payload merge (a SYNOP and its national supplement); a later one replaces
  the stored row.
- **Store**: per station, one row per report time with one `f32` per
  parameter. Reports older than `retention` plus one hour, or more than an
  hour in the future, are rejected. Every 60 s, expired rows are pruned and
  the least recently reporting stations beyond `max_stations` are evicted.
  Station lists and extents come from a snapshot rebuilt every 10 s when
  the store changed. The snapshot also lists every distinct report time,
  off-hour reports included: a
  [station grid](../engine-station-grid/README.md) over the collection
  without a `cadence` takes them as its analysis times. The collection's
  own metadata does not list them.
- **Units**: each parameter names its Table B unit, served in the shared
  display units of `ds_core::units`: K as °C, Pa as hPa, `kg m-2` as mm,
  `kg m-2 s-1` as mm/h and a WMO proportion as %. Other units, geopotential's
  `m2 s-2` among them, are served as given.
- **WIS2 deletions**: a `rel=deletion` notification removes the rows its
  `data_id` produced, from the same centre-id: with several centres
  subscribed, one centre's deletion never removes another's rows. The last
  200 000 `data_id`s are remembered. A deletion that arrives before its
  document keeps that document out, for `dedup_window` and at least an hour;
  one published after the deletion is served.
- **WIS2 downloads**: a notification without inline content is downloaded
  over https from public addresses only, with no redirect and no proxy (see
  `crates/engine-cap/README.md`, the same `[….wis2]` block).
- **WIS2 discovery records**: the WCMP2 record each notification names
  (`properties.metadata_id`) is linked from the collection's descriptions as
  `describedby` (#1356), sorted by id. Ids that are not
  `urn:wmo:md:<centre-id>:<local-id>`, or name another centre than the
  notification's topic, are ignored, and a collection keeps at
  most 64, with one WARN when it turns one away. A configured
  `[discovery] wcmp2_record` replaces them. They live in memory: a reload
  keeps them, removing the collection drops them, and a restart relearns
  them from the next notifications.
- **Persistence (WIS2 only)**: with `[server] state_dir` set, the store is
  saved as gzip-compressed JSON to `<state_dir>/<collection id>.bufr.state`
  at most every five minutes when it changed, and at shutdown. The
  shutdown flush logs its duration and size at INFO; a large store needs a
  container stop timeout longer than Docker's 10 s (see `state_dir` under
  [Server Config Fields](../../README.md#server-config-fields)). A restart
  restores it under the current `retention` and `max_stations`; an
  unreadable or invalid file means a cold start. A `data_path` source
  re-reads its files instead.
- **Reload (WIS2 only)**: a reload that rebuilds the collection hands the
  whole store, its warm-up and the deletion index to the new engine in
  memory, mapped onto the new parameters, `retention` and `max_stations`,
  with or without `state_dir`. The new engine opens a new broker session,
  so notifications published between the old engine's shutdown and the
  new subscription are missed.

## What it serves

| API | Query | Answer |
| --- | --- | --- |
| EDR | `locations` | One location per station; `datetime` keeps stations with a report in the interval. `/locations/{id}` is the station's `PointSeries`, 404 if unknown or empty in the window |
| EDR | `position` | Series of the nearest station within `position_radius_km`, else 404 |
| EDR | `area` | One `PointSeries` per station inside the polygon with data in the window; none gives an empty `CoverageCollection` |
| EDR | `radius` | The circle as a polygon, then `area` |
| Features | `/items` | One Point feature per station: `wigos_station_identifier`, `name`, `elevation`, `first_report`, `last_report`, `report_count` |
| WMS, Maps, Tiles | map | One station symbol layer per parameter: each station a marker coloured by its latest value within `max_age` |

- EDR formats: CoverageJSON (default), CSV and HTML for every query; EDR
  GeoJSON for `locations`, `position` and `radius`; a PNG plot for
  `locations` and `position`. See [api-edr](../api-edr/README.md).
- Features `/items`: `bbox` matches the station point; `datetime` keeps
  stations with at least one report in the interval; `sortby` accepts
  `last_report`, `first_report`, `report_count` and `name`; every listed
  property is filterable. The feature id is the station id; with `edr` in
  `apis`, each feature has a `related` link to that EDR location.

Built-in parameters (`builtin_parameters = true`):

| Parameter | Descriptor(s) | Served unit |
| --- | --- | --- |
| `air_temperature`, `dew_point_temperature` | `012101`/`012004`, `012103`/`012006` | °C |
| `relative_humidity` | `013003` | % |
| `pressure` (station), `pressure_msl`, `pressure_tendency_3h` | `010004`, `010051`, `010061` | hPa |
| `wind_direction`, `wind_speed` | `011001`, `011002` | deg, m s-1 |
| `wind_gust` | `011041`, first value of any period | m s-1 |
| `precipitation_{1,3,6,12,24}h` | `013011` for that period; 24 h also `013023` | mm |
| `air_temperature_{max,min}_{12,24}h` | `012111` / `012112` for that period | °C |
| `visibility`, `snow_depth` | `020001`, `013013` | m |
| `cloud_cover_total` | `020010` | % |
| `present_weather` | `020003` | code table 0 20 003 |

Each built-in but `present_weather` states its observed property as a CF
standard name (`air_temperature`, `wind_speed`, …): EDR publishes it as the
NERC vocabulary URI, and a [station grid](../engine-station-grid/README.md#corrections)
reads it to apply its default lapse rate to air temperature. A
`[[bufr.parameters]]` entry's `observed_property` is free text and states
no standard name.

## Configuration

```toml
[[collections]]
id = "obs-synop"
title = "Surface observations"
description = "SYNOP station reports decoded from BUFR"
engine_type = "bufr"
apis = ["edr", "features"]        # also "wms", "maps", "tiles"

[collections.bufr]
data_path = "data/synop"          # or a [collections.bufr.wis2] block, not both
retention = "PT24H"               # other fields and defaults: table below

[[collections.bufr.parameters]]   # replaces a built-in by name, or adds one
name = "precipitation_2h"         # [a-z0-9_]+
descriptors = ["013011"]          # Table B 0XXYYY, first match wins
unit = "kg m-2"                   # the Table B unit; served as mm
period_hours = 2                  # only for period-qualified elements
# label = "precipitation 2h"      # default: the name with _ as spaces
# observed_property = "..."       # default: the name
```

| Field | Default | Meaning |
| --- | --- | --- |
| `data_path` | – | Directory or `s3://` prefix of `.bufr`, `.bufr4`, `.bfr`, `.bin` or `.b` files |
| `wis2` | – | Shared `[….wis2]` subscription block (`Wis2Config` in `ds-core`): `topics` required, each starting with `cache/` or `origin/`; broker `mqtts://globalbroker.meteo.fr:8883` and public credentials by default |
| `poll_interval_secs` | `60` | `data_path` scan interval |
| `retention` | `PT24H` | How long reports are kept and the oldest report time accepted |
| `max_stations` | `50000` | Stations held |
| `stale_after` | `PT2H` | WIS2: degraded when no notification arrived this long |
| `position_radius_km` | `25.0` | EDR `position` search radius |
| `builtin_parameters` | `true` | `false` serves only `[[bufr.parameters]]` (at least one required) |

The map layers are on when `apis` lists `wms`, `maps` or `tiles`, or the
collection has a `[bufr.map]` section, which takes the keys and defaults of
[`[postgis.map]`](../engine-postgis/README.md#station-map-layers)
(`max_age`, `time_step`, `marker_size`, `draw_missing`). A frame reads the in-memory store: per station the latest
value in `[TIME - max_age, TIME]`. Late and corrected reports revise the
store, so the layers' cached frames follow the snapshot and an explicit
`TIME` revalidates. WMS GetFeatureInfo does not answer these layers.

Runnable examples: `collections.d/obs-bufr-local.toml` reads the fixtures
(its long `retention` keeps the dated fixtures in the window), and
`collections.d/obs-synop-wis2.toml` subscribes to WIS2 SYNOP topics.

```bash
cargo run -p server -- --collections=obs-bufr-local
curl 'localhost:8000/edr/collections/obs-bufr-local/locations'
curl 'localhost:8000/edr/collections/obs-bufr-local/position?coords=POINT(18.98%2057.44)'
curl 'localhost:8000/features/collections/obs-bufr-local/items?bbox=10,55,30,70'
```

## Health and metrics

- `data_path`: degraded after three consecutive failed scans.
- WIS2: degraded while connecting or not yet subscribed, once the broker
  has been disconnected for `degrade_after_secs` (default 120), when no
  notification arrived within `stale_after`, and until the first report
  decodes. After a cold start, or a restore from a snapshot older than
  `warmup`, it reports "warming up" (degraded) for `[bufr.wis2] warmup`,
  by default the shorter of `retention` and `PT24H`.
- `/metrics`: `bufr_stations`, `bufr_reports_stored`,
  `bufr_scans_total{result}`, `bufr_files_total`,
  `bufr_reports_total{result}` (`ingested`, `replaced`, `out_of_window`,
  `skipped`, and `nil` for NIL bulletins),
  `bufr_decode_failures_total{reason,kind}`, and the shared `wis2_*`
  families.
- Memory: `bufr_store_bytes` and `bufr_snapshot_bytes`, estimated at each
  snapshot rebuild; in WIS2 mode `bufr_deletion_index_entries` and
  `bufr_deletion_index_bytes` (about 145 MB at the 200 000 cap) and
  `wis2_dedup_entries` and `wis2_dedup_bytes` (about 140 MB at its cap).

## Limits

- `ds-bufr` implements operators 201–204, 206 and 208, with 203 only in
  uncompressed data. A message using any other operator (such as 207 or
  22x) fails and is counted.
- Local (national) descriptors are registered only for DWD (centre 78,
  local table versions 1–8). Another centre's unknown local element fails
  its message.
- Series have no vertical axis. Upper-air profiles are not served.
- Ships are keyed by call sign and placed at their newest report. Vessels
  reporting the anonymised call sign `SHIP` share one station.
- A 400 answers a response over 500 000 values (stations × times ×
  parameters), an `area` or `radius` holding more than 100 000 stations
  (with reports in the window or not), a non-rectangular polygon over 20
  million station × vertex tests, and a `radius` circle that crosses the
  antimeridian or contains a pole.
- `data_path` considers at most 50 000 listed objects per scan and skips
  files over 16 MiB.
- WIS2 has no backfill: reports published while the server was down are
  never filled in, and deletions of `data_id`s received before a restart
  have no effect.

## Testing

`cargo test -p engine-bufr` runs against three fixture sets whose expected
values come from ecCodes, not from this decoder:

- `testdata/bufr-synop/`: eight SYNOP files captured from the WIS2 Global
  Broker, used end to end (EDR, Features, retention).
- `testdata/bufr-regressions/`: one small live message per decoder edge
  case, each named in its README.
- `testdata/bufr-decoder/`: synthetic format fixtures generated with ecCodes.

The ignored `realistic_store_snapshot_size` test measures the WIS2 snapshot
of a global store; run it with `--release` and `-- --ignored --nocapture`.

Contributor rules: [CLAUDE.md](CLAUDE.md).
