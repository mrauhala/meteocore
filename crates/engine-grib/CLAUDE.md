# engine-grib crate — Claude Instructions

GRIB2 NWP data engine. Read the root `CLAUDE.md` first — Critical Rules 6–7
and 9 (the new-run probe once did 32 sequential blocking reads on one
thread) were learned here.

Only regular lat/lon grids (Template 0). Multi-parameter collections —
unlike GeoTIFF's one band per collection.

## Discovery & sources

- Discovers data via **index sidecar files** on S3/HTTP or a local
  directory; fetches messages via byte-range reads. The engine NEVER builds
  indexes itself. A listed index with a temporary name (e.g. a
  publisher's `.name.index`, #1009) or in a hidden folder below the listed
  prefix (the LIST is recursive; rsync `--delay-updates` stages files in
  `.~tmp~/`, #1029) is never fetched or marked known:
  `ds_core::temp_files::is_temporary_below`.
- **Data source (mutually exclusive):** remote
  `endpoint`+`bucket`+`prefix_pattern` (S3 with strftime/run-hour date
  templating), `[grib.azure]`+`prefix_pattern` (an Azure Blob container read
  with a SAS token, #1560: `ds_storage::build_azure_store` owns the token,
  its renewal and its failures, `Unavailable`; the engine never sees it), or
  local `data_path` (a directory of `.grib2` + index
  sidecars; also accepts an `s3://`/`http(s)://` fixed-prefix URL). For
  `data_path`, `prefix_pattern` is optional and literal (no date templating),
  appended to the URL's object prefix (or the local store root);
  index/data files must share a basename (`X.index` ↔ `X.grib2`).
- `[grib.fallback]` (#1560) is a second remote source, joined to the first
  by `DataStore::with_fallback`: the engine has one store and must not
  choose between sources. With one, an index's listed version is its size
  only, since the copies' modification times differ.
- **Run prefixes** (remote) come from the shared
  `ds_storage::discovery::expand_run_prefixes` (#817), never a local copy:
  every run of today and yesterday (`SCAN_DAYS`) up to now, each day's
  strftime date formatted and each `run_hours` hour substituted into `{run}`
  as two digits. Runs come newest first: the `max_runs` early stop,
  `settle_completed_runs` and the newest run's publishing grace (#1562,
  "Model runs" below) depend on that order. A pattern without `{run}` is
  one prefix per day. A prefix repeated across runs (no day specifier) is
  listed once; a second copy would settle the newest run.
  `validate_run_prefix_pattern` runs at load: no `%H` (the run hour is
  `{run}`), no `{`/`}` outside `{run}`, and with `{run}` a non-empty
  `run_hours` of 0–23.
- **Index formats** via `index_format`: `"ecmwf-json"` (default, JSON-lines
  as shipped by ECMWF open data) and `"wgrib2"` (colon-separated text as
  shipped by NOAA GFS).
- A forecast step is a `step::Step`, whole minutes, never a number of hours:
  a `30 min fcst` once stood at step 0, on the analysis. Print one with
  `Display` (`6 h`, `90 min`). Windows (`StepKind`) are `Step`s too, named
  in hours when whole (`APCP_acc_6h`, `0-60 min` included), else in minutes
  (`APCP_acc_15min`). wgrib2 seconds and months are refused.
- An index is one forecast step (`IndexResult::step`). HRRR's sub-hourly
  files (`wrfsubhf01`) hold four, 15 to 60 minutes, and are refused whole:
  serving them needs an index of several steps in `IndexResult`,
  `known_indexes`' data-file lookups, `passed_over` and the snapshot, and
  HRRR's Lambert grid is not decoded anyway. `subhour_tests.rs` pins the
  real file (`testdata/hrrr-subhourly`), whole and cut into one per step. An ECMWF range step
  (`"0-24"`) is its end, a step with `m` (`"90m"`) minutes; a step that cannot be read refuses the file with a
  WARN naming it, never step 0. Where an ECMWF file's lines disagree
  (`index::file_step`), its step is the one more than half of them give,
  and the lines of other steps are left out, counted in one INFO per file.
  The file is refused with the WARN when no step has more than half of its
  lines, or when its name (`<run>-<step>h-<stream>-<type>`) gives another
  step than the majority. The name can only veto: lines that all agree are
  the step whatever the name, and `…-240h-enfo-ep` holds 240 h lines among
  those of every step. The `enfo-ep` and `waef-ep` files are refused so:
  read by their first line, 1480 fields of the 240 h one were served at 75 h.
- Every IFS run's 0 h index holds `mx2t3` and `mn2t3` at step `"3"`,
  224-byte placeholders among 192 lines of step 0
  (`testdata/ecmwf-open-data`). Never catalogue a line at its own step
  instead of leaving it out: files of one run and step are merged and the
  first message of a parameter and level is the one read, so the 0 h file's
  placeholder would shadow the 3 h file's field. `mx2t3` is thus at 3 h from
  the 3 h file and absent at 0 h.
- At step 0 a maximum or minimum over the time before the step is left out
  by its ECMWF short name (`index::is_window_extremum`: `10fg`, `mx2t`,
  `mn2t`, … with or without a window length), counted in the same INFO. The
  0 h file's `10fg` is such a placeholder at the file's own step: its
  Section 4 states a maximum over 0 hours, its values are a constant 0, and
  it was served as a gust of 0 m/s everywhere. Never drop on length: the
  accumulations there (`tp`, `ssrd`, `ro`, …) are 224 bytes too, and their
  0 is right. `10fg` is thus on its own time axis (#1005), from the first
  forecast step on.
- A parser change that gives an index other entries must bump
  `catalog_state::VERSION`, or restored files keep the old ones. One that
  only accepts files refused before need not: a refused file is in neither
  `known_indexes` nor `passed_over` but in `refused`, memory only, so no
  snapshot holds it and a restart reads it (`a_restart_reads_an_index_file_the_parser_refused`).
- An index that gives no entries (not UTF-8, refused by the parser, every
  message over the length cap, or larger than `MAX_INDEX_BYTES` though
  listed within it) is remembered by path and listed version in `refused`
  (`refused.rs`), with one WARN per version from the scan. Quiet polls make
  no GET for it. It may have been cut short mid-upload under a listing that
  already states the final size, so it is read once more, at the first
  listing 10 minutes (`RETRY_AFTER`) after its first refusal, then only at
  another version; a GET that fails does not use up that read. It is
  forgotten as `passed_over` forgets. Never put it in `passed_over`: it must
  stay unread for `publication::Reads::read`. A parser refuses with an
  `Err(reason)` and logs nothing of its own for a file it refuses, or the
  second read would warn again. Pinned by `refused_tests.rs`.
- Both parsers refuse a step past `Step::MAX` (100 years):
  wgrib2 skips the record, ECMWF JSON the file, with a WARN. Compute a
  step's valid time with `Step::valid_time`, never `reference_time +
  Duration::minutes(..)`, which panics past chrono's last date, at every
  poll that reads the index again.
- Wgrib2 indexes carry only byte offsets. A message ends where the next
  record of the index starts, a record the parser skips (fractional-mb
  levels, PV surfaces) included: measured to the next record kept, GFS
  GUST:surface was 68 MB instead of 0.6 MB, and every cold GUST tile
  missed its deadline (#1390). The last record's length is
  resolved via `DataStore::head()` on a full-field fetch. A failed HEAD/read is not cached
  and remains retryable; scanning does not issue a HEAD per index.
- No length is taken on trust (#1613). `catalog::MAX_MESSAGE_LEN` (1 GiB)
  bounds every message: ECMWF JSON leaves the entry out with one WARN per
  file, wgrib2 refuses the file, a catalog snapshot holding a longer one is
  rejected whole, and `fetch_message_bytes` refuses a last record's length
  after its HEAD, before the GET. A new way for a length to enter holds it
  too. Sum lengths with `saturating_add`. `MAX_INDEX_BYTES` (16 MiB) bounds
  an index file: one listed over it is never read and is remembered with its
  listed version in `evicted_indexes` (not `passed_over`, whose files were
  read and have a run and step), so one WARN per scan that first finds
  some names the first and counts them; one the listing understates is
  cut off by its GET (`DataStore::get_many_capped`, `Capped::Over`) before
  its body and joins `refused`.
- Fetch new indexes through `DataStore::get_many` in chunks of at most eight.
  Bound the chunk as well as concurrency so raw sidecar bodies do not collect
  for the entire scan. Read and merge the newest run's first (its prefix's
  rank in the listing), each run's in natural path order (`natural_order`:
  digits as numbers, so `-6h-` before `-12h-`; ties by bytes), regardless
  of completion order; mark only successfully parsed indexes as known. A
  fixed-prefix source (a local directory, a remote `data_path`) is one
  prefix, so its indexes go in natural path order only: static data. Failed reads
  remain eligible when their prefix is next listed; a refused file waits
  (`refused`, above). Do not add per-index HEADs.
  The ignored `scan_tests::index_scan_latency_replay` test compares one versus
  eight concurrent reads over 120 indexes with 150 ms simulated GET latency.
  Run with `--ignored --nocapture`; timings are measurements, not CI gates.
- A bucket refusing GETs (`503 SlowDown`, #1530) is backed off in
  ds-storage: its request limit, starting at 16 and cut by the `SlowDown`s,
  bounds the reads in flight below the chunk. A scan's LISTs, index reads
  and metadata probes, and the pre-warm (`prewarm::Reader::Prewarm`), read
  through `store.for_background()`, at most half the limit; the read-ahead
  does not, since the next frame's request may join its GET
  (`scan_tests::a_scans_index_reads_are_background_work`). The indexes a
  stopped scan left unread (`GribSource::deferred_indexes`) keep the
  newest run publishing (`publication::Reads::deferred`) while scans list
  them, however long the throttle outlasts `PUBLISHING_GRACE`; an index
  that cannot be read still counts once
  (`run_eviction_tests::indexes_a_throttle_left_unread_keep_the_newest_run_publishing`). Once a read of a chunk
  failed, a timeout included, while the source backs off
  (`source_backing_off`), the scan reads no more indexes: the collection
  keeps what it read; that chunk's failed indexes and the later chunks are
  unread, and the run prefixes holding them are not settled, so the next
  poll lists them and reads the rest. Another collection's failures do not
  stop this scan, nor does a failure while the bucket is calm
  (`scan_tests::a_bucket_refusing_index_reads_stops_the_scan_until_the_next_poll`,
  `a_scan_reads_the_newest_run_first_and_a_refused_one_leaves_the_older`,
  `the_refused_chunks_failed_reads_leave_their_run_unsettled`). Never
  retry a refused chunk in the same scan. The metadata probes wait for a
  poll after the back-off too.
- Parameter metadata populates lazily: `scan_once` probes ≤32 messages per
  scan, at most eight concurrently, each advertised parameter in the step
  files of the newest run that has it (#1026).
  Read headers with 4 KiB read-ahead, skip local-use/unsupported grid bodies, and cap each
  fetched metadata section at 64 KiB. Use the GRIB indicator's length for tail
  probes without HEAD. Never unpack values or fill the grid cache for discovery.
  Read the fixed template-3.0 and 3.101 grid headers through the shared scan normalizer.
  Header discovery validates supported geometry and metadata, not packed values;
  a later query still validates/decodes the actual field. Unusually large or
  invalid headers remain unprobed until a successful read or full-field query.
  Pending probes continue even without new indexes, rotating past
  failures so later parameters are not starved. Time-window eviction also
  runs when discovery finds no new indexes.
  Preserve cursor order when applying concurrent results; metadata fallback
  representatives must not depend on completion order. Run on the dedicated
  poll runtime (shared fallback for CLI), propagate per-probe deadlines, and
  join all workers before returning. The ignored `metadata_probe_replay` test
  compares the old full-decode probes with header probes using a real global
  ECMWF field and simulated GET latency (`--ignored --nocapture`).

## Files found by name (`[grib.files]`, `files.rs`)

- `ScanMode::Files` replaces the whole index scan: `scan_at` hands over to
  `scan_files`. `ds_storage`'s `TemplateProber` finds the files; no
  producer's layout belongs in code, only in the config's templates.
- The catalog is `catalog_of` over `FileField { run, step, message }`, a
  pure function of the files known, built anew each scan. That struct is
  the seam: another way of learning of files gives `FileField`s and nothing
  past the catalog changes.
- Over HTTP the prober is polled through `ds_storage`'s `Listings` (one GET
  per directory) unless `listings = false`; without them it HEADs each file.
- An entry is offset 0 and the file's size. Where the listing rounds sizes
  (`Listings::sizes_are_bounds`), `length` is `None` and `at_most` the most
  the file can hold. Read ranges and weigh with `MessageEntry::size_hint`,
  and check what was read with `is_whole`, which takes the length from the
  message's Section 0; compare with `length` only where it is known.
  `read_levels` HEADs the files it reads, so that a file of several messages
  is still told by its exact size.
- `levtype` and `level` come from
  one header read per configured parameter and level (`level_of`, Code Table
  4.5), kept for the process. An unnamed surface becomes
  `surface-type-<n>`, never the ground.
- `StepKind` is `Instant` for every file: an accumulation since the run's
  start is one parameter, as ECMWF's `tp` is. The statistic from the header
  still names it.
- Without `[grib.wis2]` a run joins whole (`run_grace`), so `max_runs` never keeps an extra one
  for a publishing run. `max_seen_slots` stops the prober looking for runs
  that `max_runs` would drop.
- A scan that leaves nothing to serve says why at WARN (`log_waiting`): the
  files found, missing, failed and not looked for yet, and until when the run
  waits. A file the producer never publishes holds every run for `run_grace`.
- `note_unpublished` names in `StepFile::unpublished` the fields a step is
  known not to have: `leads` does not list it, or the run was published
  without the file (`TemplateProber::published_without`). A failed lookup, a
  file seen and gone, or one whose level is not read yet is never named, so
  a map of it stays an error (#1776). Nor is a file not announced yet: a
  step of a run in progress is served only once it has every file, and
  `published_without` is `false` until the run is published
  (`a_file_not_announced_yet_is_not_one_published_without`).
- No index snapshot is written or restored, so `catalog_state::VERSION` is
  not concerned.
- A file replaced by one of the same size keeps its cached field, as for an
  indexed source.

## Files announced over WIS2 (`[grib.wis2]`, `wis2.rs`, #1765)

- On top of `[grib.files]`, never alone: the prober finds the first catalog
  and repairs gaps, and its configured names are what a notification can
  choose from. `TemplateProber::announce` returns `Other` for any other key.
- A link is only turned into a path below `data_path`
  (`ds_wis2::AnnouncedUnder`), and the file is read through the source's own
  store. Never open a store, or make a request, from a notification's URL.
- Run, step and parameter come from the file name through the template, the
  level from the file's header, as for a file found. The notifications
  measured do not state them in fields: MSC sends `datetime: null` and no
  parameter, level or step.
- `Wis2Source::apply` does no I/O. The loop builds one catalog per `SETTLE`
  (2 s) however many files are announced: MSC sends about a hundred messages
  a second, some six of them for each file.
- One loop, `Wis2Source::run`, does scans and announcements, on the poll
  runtime. It subscribes with `Subscriber::spawn`, not `spawn_pipeline`,
  which would download every file.
- A run in progress is served by whole steps (`whole_leads`) and counts as
  publishing for `Catalog::evict` until the prober publishes it.
- `Session` tells the prober when the feed is interrupted. Every change of
  `reconnects_total` counts as one, since the broker keeps only so many
  messages for a client. The next scan then probes the runs not whole.
- An announced `length` over `MAX_MESSAGE_LEN`, or none, is left to a scan.
- `rel=deletion` only has the next scan look for the file.
- `publish_announced` asks for no directory listing. A listing then has to
  find an announced file unchanged: `Listings` keeps the exact size and adds
  the page's time
  (`an_announced_file_does_not_wait_for_a_listing`).
- The records learned go under each level collection's id
  (`ds_core::discovery::learning_ids`), and so does health.
- Left out: a source with index files. ECMWF announced the 85 files of an
  IFS run within 84 s, 7 to 22 s after their index files were in its bucket
  (four files compared, 2026-12-30). A notification could only start the
  scan early, which saves at most one `poll_interval_secs` per run.

## Unstructured grids (template 3.101, `mesh.rs`)

- `reader::decode` interpolates the cells onto a regular lattice
  (`ds_core::resample::UnstructuredGrid`), so everything past a decode sees
  an ordinary `DecodedGrid`. Never add a second sampler for the cells.
- The grids live in `Undecodable::meshes`, which every full decode of a
  source goes through; `decode_message` has none. They are keyed by
  `MeshId`, UUID and point kind: never place a field by a grid that merely
  has as many cells.
- `scan_files` loads them on the poll runtime (`load_meshes`), before a run
  on them is catalogued, and drops one only after the catalog without its
  runs is published.
- Section 3 gives no extent, so `Header::mesh` and the loaded grid do. Its
  u and v are reported earth-relative (`reader::uv_frame`): the template
  has no component flag, and the cells no axes.
- The point readers answer `Unsupported`, and the query decodes in full.

## Real index files

`real_index_tests.rs` parses and scans index files as published, in
`testdata/ecmwf-open-data`, `testdata/gfs` and `testdata/hrrr`: the step,
the messages kept with their byte ranges, the lines left out and why, the
windows, and the files that must be refused. Synthetic lines alone passed
while real files failed: every IFS 0 h index was refused once (#1667).

- A parser change keeps these tests green. Change a number only after
  counting it in the raw file, never by copying what the parser returns.
- A new provider, product or index feature adds a real file here, whole or
  cut by a rule its README states, with its URL, fetch date and licence.
- Where the parser is known to be wrong, leave the fact out with a comment
  instead of pinning it.

## Level collections

- Optional `level_types = ["single", "pressure", "model"]` expands a source
  into present/enabled `{id}-single`, `{id}-pressure`, `{id}-model` views.
  Omission retains the existing ID/canonical-level behavior.
- `GribSource` owns the single poll loop, storage and cache. Collection views
  share it; the server retains only the owner in `grib_engines`. Never spawn
  one poll loop or allocate a grid cache per view.
- A scan marks its index files known before it publishes their messages;
  `UnpublishedScan` undoes both when the scan panics in between, or the
  restarted poll loop (`ds_poll::supervise`) would skip those files as read
  and the collection would silently miss their steps
  (`interrupted_scan_tests`).
- Family catalogs, run-level lists and collection-level unions are built on
  the scan path and published with the source catalog. Drop empty steps/runs
  in each family: run selection and instances must reflect that family's data.
- Single: surface, fixed-height and named surface/layer products, no vertical
  axis; pressure: `pl`, hPa; model: `ml`, ordinal model/hybrid numbers.
  Soil/isentropic/isothermal/fractional levels are excluded.
- wgrib2's level texts are those of its `src/Level.c`; check a new one there.
  `N K level` is isothermal (surface type 20, `isothermal`: HRRR's `REFD` at
  263 K, the height where the air has that temperature), `N K isentropic
  level` type 107 (`iso`). Neither is a vertical axis or in a level view.
  Known and skipped: layers between two values, `m above mean sea level`,
  `m underground`, fractional sigma, PV surfaces. `N sigma level` maps to
  `ml` when whole, which would put `1 sigma level` on model level 1; no
  fixture has one.
- Wgrib2 named levels retain distinct level types (ground, MSL, whole
  atmosphere, tropopause, cloud ceiling, etc.). Never alias them all to `sfc`.
  Ground/MSL/whole-atmosphere products outrank named upper-air products for
  canonical selection, independent of index order. Soil layers retain both
  metre boundaries in `sol:top-bottom`; their integer level is only a legacy
  ordering hint, not the layer identity or an exposed vertical coordinate.
- `StepFile` can combine several source files at one run/step. Always use
  `StepFile::message_url(entry)` for reads; offsets are local to that origin.
- Each catalog carries a nonzero content version, hashed on the scan path
  from its runs and message identities (`content_version()`). The map
  caches key on one frame's instead (`content_version_for`, #1334): a hash
  of the drawn message's origin, offset and indexed length, selected by
  `select_run_step` and `map_message`, which `render_field` shares
  (`map_level`, the step's default product, the canonical key at the map
  level). A scan adding other steps or runs keeps a frame's cache entries; a
  late file that changes the message a frame draws (another default or
  canonical level of its step) moves its version, and explicit-time HTTP
  images still revalidate. A failed selection returns the catalog's
  version. `map_message` runs on every map request, cache hits included:
  keep it free of key copies (no `ParameterKeys` clone; `map_level` reads
  the parameter's levels in the run in place, its first without `z`).
- Upper-air EDR queries use exact levels, with no canonical-level fallback.
  Missing parameter/level pairs are null in EDR and errors in Maps. Pressure/
  model labels omit a fixed-level qualifier. The shared vertical descriptor
  feeds both EDR and Maps; single-level fields retain their label qualifiers.
- A map draws the level nearest the requested one among the drawn
  parameter's own levels in the selected run (#1477, WMS
  `nearestValue="1"`; midway the one nearer the ground,
  `ds_core::vertical::nearest`), else its own first level (`map_level`
  over `Catalog::parameter_levels`, built per run and parameter at scan
  time), never a level only other parameters, or only another run, have.
  `render_field`, `content_version_for` (through `map_message`) and
  `MapEngine::resolve_elevation` share `map_level` and `select_run_step`,
  so WMS keys its caches on, and GetFeatureInfo asks the position query
  for, the level the map shows (#1064). The run and step do not depend on
  the level; the level is resolved after them. A parameter without levels
  in the run is `None` from `resolve_elevation`, WMS's
  `InvalidDimensionValue`. EDR `z` stays exact (`selected_levels`). Pinned
  by `vertical.rs` `a_map_draws_the_selected_runs_nearest_level` and
  `a_map_draws_the_nearest_of_the_parameters_own_levels`.
- New families register through the server's background registration/recovery
  loop using the accepted config. Config reserves all enabled derived IDs.

## Unit conversion (source-driven — never hardcode parameter names)

- Conversions are driven by the WMO `(discipline, category,
  parameter_number)` triple read from message headers, not by
  short-name tables. Source units come from WMO Code Table 4.2
  (`src/units.rs`) plus per-center overlays for local parameter numbers
  192–254.
- Display conversions are mechanical: K→°C, Pa→hPa, kg m⁻²→mm,
  kg m⁻² s⁻¹→mm/h (× 3600, PRATE / ECMWF `tprate`, #1213),
  proportion→%. Geopotential (m² s⁻²) has no rule: ÷ g₀ it is geopotential
  height, another quantity, which `ds_core::geopotential` derives as a
  parameter of its own (#948); never serve it as a display unit of `z`.
  Colormap ranges use display units. The string-keyed twin
  of this table lives in `ds_core::units::display_conversion` (used by
  engine-bufr, engine-netcdf and engine-zarr); keep the two rule for rule.
  The units test
  `every_spelled_variant_has_ds_core_rule` checks each `SourceUnit` through
  its WMO spelling, and `display_rules_agree_with_ds_core_for_every_spelling`
  each spelling `parse_source_unit` reads (through
  `ds_core::units::canonical_unit`, as the twin; only tests call it). Two
  rules are GRIB-only, since no unit string identifies them: the code
  tables assign `KelvinDifference` (stays K) and ECMWF's `MetresOfWater`
  (× 1000 to mm) from the parameter. Served units come from the code table,
  already canonical (`m s-1`, `J kg-1`, `W m-2`), so unit
  normalisation (#1067 PR 6) changes no GRIB output.
- Distinguish absolute temperature from temperature differences using the
  WMO parameter semantics: dewpoint depression uses `KelvinDifference` and
  stays in K, with no Celsius zero-point offset.
- **Per-provider vocabularies are not needed.** A new provider only needs
  overlay entries if it uses local parameter numbers. ECMWF-`tcc` vs
  GFS-`TCDC`, `z` vs `HGT` are handled by construction (different triples).
- A rate accumulated over the product's interval is an amount, so the
  triple alone does not name it (#886): AIFS `cp`/`tp`/`sf` are the WMO
  rates 0/1/37, 0/1/52, 0/1/53 in template 4.8 with Code Table 4.10
  type 1, which eccodes reads as kg m⁻² (paramIds 228143/228228/228144).
  `MessageMetadata::statistic` (templates 4.8/4.11, one time range, read in
  `from_product` so probe and decode agree) feeds
  `units::lookup_with_statistic`, which maps those to the amount before
  the plain table; IFS `tprate` (0/1/52, template 4.0) stays mm/h. Add an
  `accumulated_lookup` entry only from eccodes' definition of the triple
  with `typeOfStatisticalProcessing = 1`, never from a short name.

## Model runs (#337)

Catalog keeps a `runs` map (`BTreeMap` keyed by reference time) and
implements the shared `ds_core::instances` contract (see root CLAUDE.md).
A catalog without runs (an empty or unreachable source, a mistyped
prefix) is `DataServerError::no_data_yet()` from `pinned_run`, before
either selection: a not-found on every EDR query and map render (404,
WMS GetMap's `not_found` error tile), which a `datetime` list skips,
never an `Engine` 500 (#1499).
Two selections, never mixed (#967):
- **Maps** (`select_run_step`): without a parameter (the default layer;
  M trajectories use its `covering_run`) the newest run whose published
  valid-time extent covers the time, at its nearest step; with one, only
  the steps carrying it (#1005, below). `get_raster_tile(s)`, every
  `resolve_*` override and `content_version_for` go through it: they key the #507/#521 caches, so it
  must stay the render's own selection.
- **EDR** (`resolve_run`, `grid_steps`; position, area, radius, cube, 2-D
  and Z trajectories): by intersection (`/req/core/datetime-response` A, F).
  An instant takes only the step valid at exactly that time, never the
  nearest; a window every step inside it, open ends (`MIN_UTC`/`MAX_UTC`)
  included. The run: the newest covering the window's start with a step
  inside, else the newest with any step inside (`../end`). None inside is
  `LocationNotFound` (404), which a datetime list skips. A request naming
  parameters chooses among the runs that have them all first (#1026, below).

An incomplete newest run does not hide a covering older run; explicit run
pins do not fall back. No requested datetime selects the latest run, among
those with every named parameter first (#1026); an area, radius or cube
then reads its last step carrying them all (`grid_steps`), else its last
step.

`max_runs` counts the runs that have finished publishing (#1562). The
catalog's newest run is kept on top of them while it publishes
(`Catalog::evict(max_runs, publishing)`), so its first steps add to the
horizon instead of evicting the run that covers it. `publication.rs`
tracks only that run, so the runs kept are always the newest
`max_runs + 1`: back-to-back publication (hourly runs) keeps the run just
below the newest throughout, never an older one. The grace runs on the
engine's clock, never the store's: a run publishes from when the catalog
first holds it until no scan has seen a new or rewritten index of it for
`PUBLISHING_GRACE` (`ds_storage::discovery::DEFAULT_RUN_GRACE`, 30 min).
A listed size and last-modified time only tell a rewritten file from its
earlier listing. Of the first run prefix with files, newest first (a
fixed-prefix source's one prefix), a file counts unless it was read into
an older run, and one not read yet (failed or deferred) counts when first
seen. Every listed file's version is remembered, read or not, for two
days after it was last listed (`UNREAD_MEMORY`, the prefixes a scan
lists), so an index that is never readable (not UTF-8, rejected by the
parser, a GET that keeps failing) is new once, not after every listing
that misses it. A failed or empty listing neither restarts nor ends the
grace. A sync that rewrites every file on each pass (`rsync -r` without
`-t`, a `cp` cron job) never lets the newest run finish: the collection
keeps one extra run for good, always the one just below the newest. Keep
modification times (`rsync -t` or `-a`) or move finished files into
place by rename. With `[grib] expected_steps` (#1569,
`publication::Schedule`, parsed by `GribConfig::expected_step_hours`, which
config load validates) a run of a listed run hour also finishes on the scan
that has read its last expected step: a step in the catalog, in
`passed_over`, or just dropped by `time_window` (`outside`), and no listed
index a back-off left unread. A run that ends its grace without them all
logs one WARN naming them. The setting only ends the grace early, never extends it,
and gives no response a longer cache lifetime: a finished run's files may
still be rewritten. It is not in the snapshot's `SourceRepr`, since it does
not change what an index gives; the snapshot keeps its result,
`finished_run`. Once judged
finished a run stays finished until a newer run is catalogued: a rewrite
or a stalled run's late step neither keeps an extra run again nor has the
hourly re-list read back an evicted one. While it publishes, or on a cold
start (an empty catalog, which cannot tell), the scan lists one more run
prefix, so a start during publication finds the run being replaced; a cold
start afterwards reads one more run and keeps it for the grace. A restart
whose snapshot names the newest run as finished does neither (#1603,
"Catalog snapshot" below). A scan
without new indexes still evicts once the grace passes. A settled run
prefix the scan skips counts toward that budget as when it was listed
(#1567): without it, each poll after a restart listed, read and evicted
the run below those the first scan settled, back through the scan
window. The index files of a run `max_runs` evicted that the evicting
scan listed are remembered with their listed version
(`evicted_indexes`, memory only) and not read again while listed
unchanged: a fixed-prefix source, or a remote day's prefix holding
several runs, lists them on every poll, which read them all again. One
written again is read again, since a sync may reuse a file name for a
newer run. Each is forgotten `EVICTED_MEMORY` (`SCAN_DAYS`) after a scan
last listed it. An index read and not catalogued is remembered apart, in
`passed_over` (memory, `passed_over.rs`), by the version it was read at:
one the `parameters` filter emptied (#1604), or one whose step was outside
`time_window`, which is read again once that step enters the window. It is
in neither the catalog nor `known_indexes`. An entry goes when a full
listing of its prefix lacks the file, or `EVICTED_MEMORY` after a scan
last listed it. A step gets its `StepFile` from its first file with a kept
message, so one the filter empties is on no axis: it was advertised, and
its default map was a 500. An emptied file read into the newest run still
counts as that run publishing. Pinned by `passed_over_tests.rs`, and the
quiet polls and evicted runs by
`quiet_polls_after_a_restart_list_only_the_kept_runs` and
`a_directory_of_more_runs_than_max_runs_reads_no_index_on_a_quiet_poll`
(`run_eviction_tests.rs`, over a `TestStore` counting LISTs and index
GETs per poll). Every run
accessor reads the catalog's `runs`, so instances, `run_times`, the map
axes and defaults and both run selections include the run kept on top.
The cache demands (#1309) count fields, not runs. Pinned by
`run_eviction_tests.rs` and `publication.rs`'s tests.

Each run also has canonical `(parameter, level type, level)` selectors,
rebuilt with `Catalog::refresh_metadata` before publication. Metadata
probes and all query paths share these selectors. A missing canonical level
is null in a position series and an error in a map request or an area that
names the parameter (a defaulted area parameter is null); never
silently substitute an upper-air field. Metadata is cached by that full
identity, so historical runs with different selected levels keep their labels.
Pressure/model views may reuse metadata from a probed or decoded level of the same
parameter and level type until the exact level is decoded. Keep this fallback
indexed alongside the exact cache under one lock; never scan all cached levels
on the request path. Single-level and legacy views require exact metadata.

## Catalog snapshot (#1559)

With `[server] state_dir`, a source keeps its catalog's index files in the
server's state store under `<collection id>.grib` (`catalog_state.rs`),
through `ds_core::state` only: the `Arc<dyn StateStore>` the server hands
`GribEngine::new_with_state`, `collection_key`, and a `StateWriter` with
`WRITE_POLICY` (a changed catalog at most every 5 min, an unchanged one
hourly, failures warned every 15 min). Never a path, never a writer of its
own. The poll loop writes it after each scan, on the poll runtime, and
`shutdown()` flushes it whatever the policy says (the server runs it in
`flush_state!`, beside CAP and BUFR); nothing on a request path writes.
The flush takes the catalog last published and `known_indexes` under its
lock for the encode only, never waiting for a scan in progress, so it is
one encode and save (about 40 ms for three IFS runs). A crash reads again
at most the index files of the polls since the last write.
The revision is the catalog's `content_version` with the restored
entries' generation, so a quiet catalog is not rewritten every poll.

- **Restore replaces reads, never listings.** `build` decodes the snapshot
  into `GribSource::restored` before the first scan; the scan lists as a
  cold start does, and an index file listed at the size and last-modified
  time the snapshot holds (`known_indexes` keeps each file's listed
  version) is taken from it instead of read (`Restored::take`). One
  listed with another version is read; one a full listing of its prefix
  lacks is dropped (`forget_below`). Taken and read files merge in the
  cold start's sorted order, so the catalog is the cold start's (pinned
  by `a_restart_reads_no_index_file_the_snapshot_holds`, which compares
  `content_version`). Entries below a prefix no scan listed stay for
  `RESTORED_MEMORY` (two days) after the first scan and are written back,
  so a restart during a store outage keeps the snapshot.
- **What a snapshot holds**: per index file its path, listed size and
  last-modified time, run, step in minutes and messages after the `parameters`
  filter, derived from the catalog and `known_indexes` at write time; no
  copy of the entries is kept in memory. A file the filter emptied is an
  entry without messages (#1604), from `passed_over`: a restart takes it
  into `passed_over` again, never into the catalog. A snapshot is rejected whole,
  logged at INFO, never a load error, when its format, version,
  collection or source settings (`SourceRepr`: store, index format and
  suffixes, `parameters`) differ, or it is malformed: the first scan then
  reads every index file. Bump `VERSION` on any non-additive change.
- **`finished_run`** (#1603) names the newest run once `Publication` has
  judged it finished, by the grace or by `expected_steps`; absent while it
  publishes, and in an older build's snapshot (an additive field, so no `VERSION` bump). A restart takes it
  into `Publication::restored`, so no extra run is kept for the grace, and
  its first scan lists `max_runs` runs, not one more, once the newest prefix
  with files lists that run's files as the snapshot holds them
  (`Restored::holds_run`): no GET for the run below the kept ones. A newer
  run, a file written again or the kept runs gone from the store fall back
  to one run more. `Publication` keeps its run over a scan that finds the
  catalog empty, so an outage at boot does not lose it. Never store the
  evicted runs' files for this instead (next bullet). Pinned by
  `a_quiet_restart_does_not_read_the_run_below_the_kept_ones` and the three
  tests after it.
- **Not in it**: `evicted_indexes` (#1567), `refused`, the files `time_window`
  dropped (read once more after a restart; an entry without messages would
  keep one unread when its step enters the window),
  the settled prefixes and the deferred reads (#1530). A restart rebuilds
  them as a cold start does: a
  fixed-prefix source reads its evicted runs' index files once more
  (`a_restart_reads_the_runs_max_runs_evicted_once`). Persisting the
  evicted memory would make a restart skip older runs even when the runs
  kept have left the store.
- Size: three runs of 290 ECMWF index files of 164 messages are 1.2 MB
  gzipped (the format notes in `catalog_state.rs`;
  `snapshot_size_of_an_ecmwf_run`, `--ignored --nocapture`).

## JPEG 2000 (template 5.40)

`grib` decodes it with `hayro-jpeg2000` (Rust, `forbid(unsafe_code)`), not
OpenJPEG: on a 2400 × 1201 GDPS field both take about 0.16 s and give the
same values. The decoder sizes its buffers by the image the codestream
declares, so `jpeg2000::check_codestream` first holds that image to the
encoded values, one component, no subsampling. There are no partial reads:
a point query decodes the whole field, as a map does.

## v1 limitations (GFS)

- Only regular lat/lon grids (Template 0) — gaussian-grid products
  (`gdas.*`) fail loudly.
- All rectangular scan orders are normalized to eastward columns and
  north-to-south rows using the decoder's grid-index iterator. Basic-angle
  units are honored; unsupported staggered scan flags are rejected.
- `acc fcst` and `ave fcst` records over windows of minutes, hours or days
  are preserved (#80). wgrib2 reduces a window to days when its start and length
  are both whole days (GFS APCP: `0-30 hour` at f030, `0-1 day` at f024);
  `parse_wgrib2_step` turns every unit into a `Step`, so `0-16 day acc fcst` is
  `APCP_acc_384h`. A parser change that gives an index other entries must
  bump `catalog_state::VERSION`, or restored files keep the old ones.
  They use distinct keys (`APCP_acc_6h`, `DSWRF_avg_6h`), so two window
  lengths or an instantaneous field at the same valid time cannot collide.
  The `MessageEntry` retains the original start/end; EDR reports the window
  end and labels carry the duration. Config `parameters = ["APCP"]` includes
  its window variants; an exact key selects one duration. Discover keys
  from the collection before querying. Existing max/min keys remain unchanged.
  Repeated identical catalog keys at different offsets are ambiguous (the real
  GFS f006 fixture has repeated `APCP_acc_6h` and `ACPCP_acc_6h` surface records).
  After parameter/family filtering, scan emits at most one warning summarizing
  ambiguous files/records with an example and both offsets; full per-record
  details are DEBUG. Queries preserve first-record selection. The index alone
  cannot establish payload equivalence or expose an omitted product discriminator.
  Log the optional vertical level as `grib_level`, never `level`: flattened
  JSON reserves `level` for severity, and a duplicate key hides WARN in Loki.
- Source units still come from the decoded WMO triple: no automatic division
  by window length. Precipitation kg/m² displays as mm; already-averaged flux
  W/m² stays W/m², and energy in J/m² stays energy. ECMWF JSON sidecars retain
  their existing naming/semantics; this change does not infer missing windows.
- Parameter discovery and bounded metadata probes include every step of
  every retained run: the analysis step commonly has no aggregates. An aggregate
  absent from a time step is a null in a position series, never a zero.
  A wgrib2 index with several steps or window ends is rejected rather than assigning
  all its records the first record's time.
- Strongly advise a `parameters` filter with `index_format = "wgrib2"` — a
  single GFS 0.25° file has ~700 messages.
- CCSDS/AEC compression needs the `libaec` C library (via `libaec-sys`).
  libaec 1.1.8 is vendored with its `libaec-sys` crate in
  `third-party/libaec-sys`, which the root manifest's `[patch.crates-io]`
  puts in place of crates.io's (that bundles 1.1.4), so `grib` links it too.
  Update it as its README says: the release tarball extracted as
  `libaec-<version>/` without the autotools files, `LIBAEC_DIR` in
  `build.rs`, the `+libaec-<version>` of its version, then
  `cargo update -p libaec-sys` and the CCSDS tests;
  `ccsds::tests::the_linked_libaec_is_at_least_1_1_8` fails if crates.io's
  copy comes back.

## Decoded-grid memory

- The GRIB decoder produces `f32`; retain those values in `DecodedGrid` to
  avoid doubling every cached buffer. Widen samples to `f64` before interpolation
  or display conversion. Coordinates and EDR outputs remain `f64`.
- Map tiles are `RasterValues::F32` (#475): `DecodedGrid::resample_f32` runs
  the same f64 sampling as `resample` (one walk, `resample_each`), fuses the
  display conversion, and narrows each result to f32 with NaN as nodata —
  4 B/px instead of a boxed 16. Values are exactly the old f64 ones `as f32`
  (`tests/local_source.rs` pins this on the fixture for all three CRS paths);
  keep `resample` returning f64 for the bench fingerprint.
- CRS:84 and EPSG:3857 map tiles are sampled separably (#1331). On these two
  outputs `project_node`'s longitude never reads `fy` and its latitude never
  reads `fx`, and `lonlat_to_src_px` is per axis too, so `resample_each` maps
  each output column to a source column and each output row to a source row
  once, then calls `bilinear_at` per pixel. Never call `project_node` per
  pixel there (Critical Rule 5). `cache/sampler_tests.rs` keeps the old
  per-pixel walk as the bit-for-bit reference. An `OutputCrs` whose longitude
  depends on the row, or latitude on the column, belongs on `ProjectionGrid`,
  not in this arm.
- EPSG:3035/3067 maps give `ProjectionGrid::build_2d_periodic` the column
  period of every grid, regional ones too, and move each sampled column into
  the grid's turn with `Lattice::col_in_frame`, `lon_in_frame`'s twin: the
  output inverse's longitudes are within half a turn of the projection's
  centre, so without it a grid stored 160..200°E drew nothing east of 180°,
  and a cell across EPSG:3035's cut (170°W) refined to the cell cap and
  answered 503. `seam_tests.rs` checks every pixel of such maps in each
  output CRS and world copy, `server/tests/grib_antimeridian_maps.rs` the
  WMS meta-tiles, Maps, Tiles and the advertised extents.
- This sampler is not `ds_core::resample::SourceGrid` (#1172), and moving to
  it changes pixels: EPSG:3857 maps each pixel exactly here, SourceGrid
  through its projection grid; a regional grid draws nothing west or north
  of its first node here, half a cell more there; a NaN neighbour falls back
  to the first valid corner here, the nearest cell there; and the display
  conversion runs before narrowing here. `cache/sampler_tests.rs` pins the
  two bit-equal where they agree on the committed global field: CRS84 and
  projected output, both forms of the seam box, the #323 Arctic tile. A
  sampler change that breaks it is a drift from the shared rules.
- Cache weights include allocated value capacity and key/structure overhead.
  Keep the entry-size estimate aligned with the 4 MiB typical global field.
- The grid cache's hot share leaves its cold ring room for a 0.1° field
  (`ds_cache::hot_allocation_holding` over `LARGEST_GRID_NODES`, #1332):
  0.894 at 256 MiB, 0.947 at 512 MiB, 0.97 from 1 GiB, and the default
  0.97 below 52 MiB, where no share both admits such a field and leaves it
  room. Once the hot ring is full quick_cache admits a new entry to the
  cold ring, and a single-flight fill links it there before evicting, so a
  fill heavier than that ring evicts itself unread: at 0.97 each 0.1°
  meta-tiled frame decoded its field again at its next tile, 46 decodes
  for a 24-frame loop. `LARGEST_GRID_NODES` is an assumption, since the
  cache is built before the first decode publishes the geometry; raise it
  before serving a finer global grid. Its cost: a small cache of coarser
  grids gives up hot ring, at 64 MiB a 0.25° one-lookup-per-frame loop
  longer than the cache decodes 15 instead of 9 on its first pass.
- A reload resizes the grid, message and point-index caches in place
  (`GribEngine::apply_cache_sizes`, #1311), but a resize keeps the hot share
  the cache was built with. `resizes_caches_in_place` allows it only while
  each cache stays on or off and its kept share still holds a 0.1° fill at
  the new size (`ds_cache::holding_keeps`), or equals the share a new cache
  would get. A growth from a holding share is in place; a shrink below the
  size it was built for is not, nor a cache built under 52 MiB (at 0.97)
  grown to a size whose 3 % cold ring holds no 0.1° field. Those rebuild
  the engine. `GribSource.config` keeps the sizes it was built with; read
  live sizes from the caches.
- Run `cargo run --release -p engine-grib --example bench_grid_cache` for a
  reproducible memory/cache replay and sampling benchmark using the committed
  ECMWF fixture. It prints a query-output fingerprint for before/after checks;
  timings are machine-dependent and are not CI thresholds.

## Compressed-message cache

- `message_cache_mb` is an optional additional per-source memory budget, default
  `0` (disabled). `GribSource` owns it alongside the decoded cache; level views
  and all query APIs share it. Keep metadata header probes out of both caches.
- A decoded-grid miss can reuse the compressed message and decode it again.
  On a compressed-cache miss, share the fetch through `ByteBoundedCache` and
  admit bytes only after decoding succeeds, or, for a CCSDS point read, after
  the index build (through the query's points, #1337) or RSI decode succeeds
  (#1300). Reuse that cold decode;
  failed reads, invalid payloads and expired fills must remain retryable
  (#749, #757: a payload replaced in place, corrupt or cut short at first,
  decodes on a later read). A payload whose full decode failed is retried
  after `reader::UNDECODABLE_RETRY_AFTER` (10 minutes, the default poll
  interval): until then `reader::Undecodable` (see "What `grib` takes on
  trust" below) answers its error again with no fetch or decode.
- The cache is one shard (`new_single_shard_with_hot_allocation`): a
  position query plans residency with `holds(messages, bytes)` (#1301),
  which counts each message's key and node overhead, not only its indexed
  length. Sharded, 1024 MiB was 64 shards of 16 MiB on 12 CPUs. Its hot
  share follows the grid cache's rule for a message as large as a decoded
  0.1° field, which bounds a packed one: 0.97 from 1 GiB.
- A window `holds` approved is filled with `get_with(.., window = true, ..)`,
  which `keep`s each fill (#1340). Marked read, quick_cache promotes it to
  the hot ring instead of evicting it from the cold one. Unkept, a full
  1 GiB cache held only the last ~30 MiB of a window, and a repeated query
  took four runs to stick. Map fills (`read`) are never kept: one-off reads
  must leave first.
  `message_cache::tests::a_full_cache_keeps_a_cold_position_window_for_its_next_run`
  pins it through the real position path.
- Every insert into the message cache takes `MessageCache::admit`'s lock,
  a kept fill through its `keep` (#1425): requests' fills, kept or not,
  the pre-warm's and the read-ahead's. Hold it across the insert and keep
  only, never a fetch or a decode. A fill evicted by another insert before
  its keep was put back past the hot ring's target, and trimming back cost
  a window larger than the hot target one of its own messages
  (`a_window_fill_paused_before_its_keep_costs_the_window_nothing`).
- Pre-warm (#1335, `prewarm.rs`): position queries note per source the
  `ParameterKey` of every message they read (`RecentReads`, once per query
  in `sample_parameters`, at most 256 keys, memory only: after a restart
  nothing pre-warms until clients read again). A derived wind notes its
  u/v; WMS GetFeatureInfo counts (it is a position query); area, radius,
  cube, trajectory and maps do not. After `scan_at` publishes,
  `prewarm_new_steps` takes the newest run's messages of the keys read
  within 24 h that the previous catalog lacked, earliest steps first,
  within 25 % of `message_cache_mb` per run, stopping at the first that
  does not fit. A key is skipped while `holds` rejects its own messages
  over the run (a query over it goes `Partial`); the other keys are still
  planned. Checking all keys together would switch the pre-warm off where
  it matters: five keys × 85 steps of 0.25° IFS is about 640 MB against a
  512 MiB cache. Fetches run as `run_field_jobs` at 2 in flight on the
  scan's runtime (the poll runtime), under `BackgroundGets` permits
  shared with the map read-ahead (below), each a
  `get_range_on_with_budget(.., FetchBudget::Background)`, under a 120 s
  deadline per poll, which the poll loop waits for. Before admission,
  `index_message` builds the complete point index (`Reach::Full`, #1337),
  else decodes in full. Messages a poll did not fetch
  (failed, cut off, over the share) are left to queries; later polls
  consider only newer messages.
- `MessageCache::prewarm` fetches outside the single-flight, so a request
  never waits on a background GET past its deadline. It then claims the key
  with zero wait, inserts and `keep`s it: in a full cache an unkept fill
  goes to the cold ring and the next one evicts it
  (`prewarm::tests::a_prewarm_into_a_full_cache_keeps_every_message_it_fetched`
  fails without `keep`). Resident messages are not fetched; a fill counts no
  hit or miss. With `prewarm` on, or the map read-ahead (`read_ahead`,
  on by default), the cache is built `prewarmed()`: the cache-plan
  caveat, and elastic memory neither lends nor decays it (#1314). `/metrics`: `grib_prewarm_{gets,bytes,hits}_total`;
  hits counts a pre-warmed message's first request read, from an unread set
  of at most 4096 keys pruned to resident ones before each pre-warm, and
  forgotten when a request fills the key itself.
  `[grib] prewarm = false` turns it off.
  While the source backs off (`GribEngine::source_backing_off`, #1530) a
  poll's pre-warm fetches nothing and one under way stops before its next
  GET; the rest is kept (`Prewarm::deferred`, one run, dropped once a newer
  run is the newest) and fetched first by the first poll after the back-off
  clears, a poll with no new index included. Its bytes come off the share
  the new plan may take. The map read-ahead plans no frame and drops
  queued fetches meanwhile.
- Map read-ahead (#1335, `readahead.rs`): after `get_raster_tile(s)` draws
  step k, `read_ahead_after` plans the messages `map_message` would draw at
  the run's next `[grib] read_ahead` steps carrying the parameters
  (`CarriedSteps::after`; default 3, at most 12, `0` off): forward and
  within the run only. Gated on animation: the view (`view_id`: view,
  parameters, z, run, bbox, size, CRS kind) must have drawn the carried
  step before k (`CarriedSteps::before`) within 60 s, so a static view
  costs no speculative GET. Once per frame (`frame_id`) for 5 min, so a
  loop's later passes plan again; `publish_catalog` clears the plans.
  Skipped: a message resident in the message cache, one whose grid the grid
  cache holds (`GridCache::contains`), one queued or in flight.
- Room, not a per-run share: what is queued, in flight and fetched unread
  (`MessageCache::read_ahead_unread`, evicted fills pruned) stays within
  half `MessageCache::cold_room` and 25 % of the cache, nearest steps
  first. Unkept fills wait in the cold ring with the maps' own; more would
  evict the next frame before it is drawn
  (`a_loop_of_large_frames_in_a_full_cache_reads_ahead_within_half_the_cold_ring`).
  A read, an eviction unread or a failed fetch gives the weight back, and
  a fill unread for `UNREAD_FOR` (2 min) stops counting, though it may stay
  cached: an abandoned animation in a cache under no pressure would hold
  the room for good
  (`abandoned_fills_stop_holding_the_room_after_a_while`). Its later first
  read still counts a hit: the GET was saved. The room is the
  read-ahead's own: the pre-warm spends its share at once as a poll
  catalogues new steps. At most 32 queued.
- The plan runs on the render's thread with no I/O; the fetches on at most
  2 workers per source on the GRIB I/O runtime (`runtime::spawn_background`,
  `block_in_place`), so the render returns at once
  (`the_triggering_render_does_not_wait_for_the_read_ahead`). Each GET takes
  a `BackgroundGets` permit before claiming the fill, shared with the
  pre-warm, so the two keep 2 GETs in flight together, never 4
  (`the_read_ahead_keeps_two_gets_in_flight_with_the_prewarm`), then
  `get_range_on_with_budget(.., FetchBudget::Background)`. A `Job` guard
  finishes each fetch on every path, a panic included.
- `MessageCache::read_ahead` holds no single-flight claim: `quick_cache`
  admits a claimed fill that had waiters as referenced
  (`referenced = !waiters.is_empty()`), so a client catching up with its
  read-ahead promoted every frame
  (`a_read_ahead_fill_a_request_joined_leaves_the_hot_ring_alone`: 3 of 36
  hot entries left). It marks the key in `Filling` with a signal of its
  own, probes for a request's claim (taken: it stands down), fetches,
  admits with a plain unreferenced `insert`, and raises the signal as the
  mark drops. `get_with` takes its claim before reading the mark, so of a
  request and a read-ahead one always sees the other and the message is
  fetched once. A request that finds a mark waits on the signal, for half
  its remaining time with a deadline (then reads around the cache, a
  bypass), as long as the fetch takes without one, then takes the first
  read by peek. Another reader's claimed fill is waited on until the
  request's deadline (#1399), then `DeadlineExceeded`, and that fill lands
  for the readers after it; without a deadline, as long as it takes
  (`message_cache/join_tests.rs`).
- Point-index builds (`points_from`, `complex_points_from`) single-flight
  a CPU decode of bytes the builder already holds, no I/O, so a waiter
  waits one decode at most and the wait carries no deadline.
- Scan resistance (#1340): a request's first read of a fill is a
  `ByteBoundedCache::peek` (`first_read_ahead`), no recency, as a map's own
  fill is never looked up again; a lookup would promote every frame and
  evict the hot ring
  (`an_animation_read_ahead_keeps_what_the_hot_ring_holds`). Fills are
  admitted undecoded, the one exception to admitting bytes only after a
  decode, and not kept. `MessageCache::decoded` accepts a fill once a
  reader decodes or indexes it, and evicts one a reader cannot, map or
  point path, never a message a reader admitted itself
  (`only_an_unchecked_read_ahead_fill_leaves_when_a_reader_cannot_parse_it`).
  Decoding in the worker would only validate: its grid would save a 0.25°
  frame only its decode, and a 0.1° source's grids ahead cannot share a
  cold ring sized for one (#1332). `/metrics`:
  `grib_read_ahead_{gets,bytes,hits}_total`, hits a fill's first request
  read, a request that joined it included; a request filling the key
  itself forgets it.
- Known limits: a client animating every second or third step never
  passes the previous-step gate; a frame planned within 5 min is not
  planned again after an eviction; the unread weight is read outside the
  queue's lock, so the room can overshoot by the at most 2 fills in flight.
- Key by source-local path, offset and indexed length. Like the decoded cache,
  this assumes immutable files at a given path/offset; engine reconstruction
  clears both caches. Changing the cache configuration triggers reconstruction
  through normal config equality; unchanged reloads preserve the warm caches.
- Retained `Bytes` must own just the message, not a slice backed by an entire
  object. Count payload/key/node overhead; oversized messages are served but
  not retained. Range arithmetic must reject overflow/zero lengths and short
  reads before admission.
- `/metrics` exposes `grib_message_cache_{hits_total,misses_total,bytes,
  capacity_bytes}` under the source collection ID, once per owner. Message hits
  count reuse after decoded-grid misses, not every query field.
  The grid and message caches keep a ghost ring (#1308).
- The server enters the grid, message and point-index caches in the memory
  plan (`cache_plan::register_grib`, #1306) through the same accessors
  `/metrics` reads, scoped to the source's collection id. A new per-source
  cache adds its entry there.
- The ignored `message_cache::tests::repeated_forecast_latency_replay` replays
  two different coordinates over 120 real global fields with 150 ms simulated
  GET latency, comparing 256 MiB decoded-only caching with an additional
  128 MiB message cache. It checks identical samples and reports timings/read
  bytes; no wall-clock thresholds belong in CI. Its 120-field window exceeds
  the 256 MiB grid cache, so it reads around it (#1297); the message cache is
  what serves the second coordinate.

Default Maps parameter selection preserves the first previously supported
near-surface product before considering acc/ave records, regardless of index
ordering. Aggregate-only collections fall back to their first aggregate;
upper-air-only collections to their first message. Raster metadata and actual
rendering share `StepFile::default_message` so default labels/units agree.
EDR queries without `parameter-name` (position, trajectory, area/radius,
cube) return `default_parameters` instead, every parameter of the view
(EDR 1.2 `/req/edr/parameter-name-response` A, #966): every key of a
pressure/model view, else the products of the selected steps, near-surface
ones only in the legacy layout.
A query with `parameter-name` passes it through `requested_parameters`
first (#1493), on every layout: `select_parameters` over the view's
advertised names (`Catalog::param_names`, the `get_parameters` order), so
a case variant becomes the catalog's spelling and an unknown name is the
shared 400, before `resolve_run`/`covering_run` and `grid_steps` see the
names. Run selection then prefers runs by the canonical names. Pinned by
`parameter_name_tests.rs` and `tests/local_source.rs`.

## Keep floors (#1314)

- `publish_keeps` (after each catalog publish) publishes the message
  cache's keep floor through `discovery::keep_slot`, `message_keep`: the
  default message of the step `select_run_step(catalog, &[], None, None)`
  draws, weighed by `message_weight`, none after a quiet day
  (`when_quiet(0)`); only with a message cache. Pinned by
  `a_source_keeps_its_default_message` (against the cache's own weight
  after a map read).
- No other keeps. The grid cache holds decoded grids, which a first view
  can rebuild from messages. The point-index cache is `Class::Fixed` in
  the plan: no rule sizes it and elastic memory never moves it, so a keep
  would only cost a per-poll walk of its entries.
- A trade, by intent: the poll's pre-warm and a map's read-ahead are a
  share of the message cache's *current* capacity (`SHARE_PERCENT`, 25 %).
  While tier 2 has taken an idle message cache down to its keep, the next
  run's pre-warm is a quarter of that smaller cache. Sizing it from the
  configured size instead would pre-warm into a cache too small to hold
  it, evicting the newest run's messages it just fetched. The source is
  idle when tier 2 takes from it, so a smaller pre-warm costs a first view
  at most; once read again, the cache recalls what tier 2 took at 5 % of
  its grant a tick (`MoveKind::Recall`), and the pre-warm grows with it.

## Per-parameter time axes (#1005)

- Hour-window aggregates (`PRATE_avg_6h`) and maxima absent from the
  analysis (`TMAX`) exist at some steps only. `Catalog::refresh_metadata`
  records per run the steps carrying each parameter some steps lack
  (`partial_steps`, one pass over the messages) and each advertised
  parameter's valid times over the retained runs, kept where they differ
  from the collection's (`parameter_times`). A step carries a parameter at
  its run's canonical key; in a pressure/model family at any level.
- `MapEngine::parameter_times` and `EdrEngine::get_parameter_available_times`
  read that snapshot (an `Arc` clone). The API layers then give the WMS
  child layer its own `time` dimension and default, and Maps/Tiles/EDR
  `parameter_names` its own `extent.temporal`. `RasterInfo.times` stays the
  union. The advertised parameters are every retained run's (#1026, below).
- Map selection of a parameter (`select_run_step`, `CarriedSteps`), over
  the pinned run, else the runs newest first:
  1. the first whose carrying steps span the time, at the nearest of them;
  2. else, the time inside any run's steps, the carrying step nearest it
     in any of them, the newer run's on a tie (WMS `nearestValue`);
  3. else the time is outside the data: the default layer's 400.

  No carrying step is `LocationNotFound` (404); `None` is the newest
  carrying run's last carrying step. Several parameters
  (`get_raster_tiles`, `resolve_parameters_time`, DerivedWind's u/v) use
  the steps carrying all of them.
- The run depends on the parameter: an aggregate the newest run lacks at
  that time renders from an older run. Hence
  `MapEngine::resolve_parameter_reference_time`, which the API layers call
  instead of `resolve_reference_time`. Pinning the run it returns must
  re-select the same step at the request and at that step's time:
  `resolved_keys_render_the_same_pixels_as_the_request` sweeps it. So with
  a pin, rule 2 accepts a time outside the pinned run's own steps only when
  the unpinned selection chooses that run; any other pin outside its steps
  is the default layer's 400, never the pinned run's edge step.
- A map's message (`map_message` → `canonical_message`) is looked up only
  after `select_run_step` and `map_level` have checked the request, whose
  errors stay the client's (an unadvertised parameter, a time outside the
  data: 400; a pinned run without a carrying step: 404). So what is still
  missing there is the data's fault, an `Engine` error (#1506): a run
  selected for a parameter that lacks it, or a step without the field at
  the level drawn (an incomplete step file, such as a pressure view's step
  missing one of the parameter's levels). Only a step known not to have
  been published with the field (`StepFile::unpublished`, `[grib.files]`)
  makes it `Drawn::Unpublished`, a nodata tile, whose content version is not
  any message's: the tile does not outlive a late file. An index names no
  such field, so an indexed source keeps the error. WMS draws the error tile the
  `WmsErrorTiles` alert counts (`internal`); Maps and Tiles answer 500. A
  503 would promise that a retry helps. EDR keeps its own rules (null in a
  position series, 400 in an area naming the parameter).
- Tests: `parameter_times_tests.rs` (two synthetic runs, and the real GFS
  2026-04-08 f000/f003/f006 sidecars in `testdata/gfs`), and
  `server/tests/grib_parameter_times.rs` (WMS capabilities and GetMap cache
  keys, Maps, EDR metadata, through `DerivedWind`; with two runs, the run
  WMS, Maps and Tiles render and key where the newest lacks the window).

## Parameters over retained runs (#1026)

- A new run's analysis, typically one scan cycle on its own, lacks every
  window and maximum, and a run may drop a parameter altogether.
  `Catalog::refresh_metadata` therefore advertises the union over every
  retained run, newest run first (its index order, then each older run's
  other names), so the order holds once the new run has them all.
  `refresh_families` calls it for each level view: the views union alike.
  WMS layers, Maps/Tiles and EDR `parameter_names` all read that list.
- `Catalog::advertised_keys`: each name's canonical key in the newest run
  that has it. Labels and units (`param_metadata`), the metadata probes and
  the wind facts read it, so an older run's parameter is never a bare name
  with an empty unit. `has_parameter` reads it too (O(log n)).
- Maps need no other change: `select_run_step` already walks every run, so a
  parameter the newest run lacks renders, and keys (#507/#521), an older
  run's step, `None` that run's last carrying step. Several parameters'
  run is `resolve_parameters_reference_time`, the same selection.
- EDR (`resolve_run`) and an M trajectory (`covering_run`) take the runs
  that have every named parameter first (`preferring_runs_with`), then,
  when none of those qualifies, every run as before. Without
  `parameter-name`, or naming only what the newest run has, nothing
  changes; an explicit run pin never falls back. Without a datetime, an
  area, radius or cube reads the last step of that run carrying every
  named parameter (`grid_steps`, as a map without `TIME` renders), so
  `TCDC_avg_3h` is not the 400 of a last step that lacks it.
- `DerivedWind::speed_tile` resolves an unpinned render's run over u and v
  (`resolve_parameters_reference_time`) before reading either component:
  `get_raster_tile` with `None` per component would pick each one's own
  run, the new run's u with the old run's v, unlike the keyed render.
- A parameter dropped from the newer runs stays advertised until
  `max_runs` (or the `time_window`) evicts the last run that has it.
- Tests: `retained_runs_tests.rs` (a complete 00Z run next to a 06Z run
  with only its analysis: advertisement and order, labels and units, map
  selection and the cache-key sweep, EDR position and area, an area of a
  window the last step lacks, an M trajectory, eviction, a pressure view's
  position and cube, and a v component only the older run has, with the
  derived speed's direct-versus-keyed sweep).

## Position queries

- `query_positions` samples every requested coordinate from each field once,
  even when the decoded-grid cache is disabled or smaller than the forecast
  window. Single-point, single-level and profile queries share this path;
  every parameter's fields go through one `run_field_jobs` run. Fields go
  through `position_samples`: CCSDS fields through the point index (see
  "CCSDS point reads"), others through `fetch_grid_by_entry`.
- Every EDR field query (position, trajectory, area/radius, cube) reads
  under one `GribEngine::field_plan` (#1297), built from the count of all
  its fields, the first geometry field included, and the view's published
  `RasterInfo::grid_size` (an `Arc` clone, never a decode):
  - concurrency: `runtime::field_concurrency`, `FIELD_MEMORY` (256 MiB of
    decoded f32) over one field, clamped to `FIELD_CONCURRENCY` (4) ..
    `MAX_FIELD_JOBS` (16): 16 at 0.25°, 10 at 0.1°, 4 without a published
    geometry. EDR admits at most `query_workers()` (≤ 8) queries, so GRIB
    EDR queries together hold ≤ 2 GiB decoded plus decode transients;
    there is no GRIB read budget. Change the constants with that sum in mind.
  - fill: `GridFill::Bypass` when fields × `GridCache::estimated_weight`
    exceed `grid_cache_mb` (`GridCache::holds`). `GridCache::get_or_join`
    uses a resident grid or awaits a fill in flight (no longer than the
    deadline), else the field is read without inserting; the message cache
    still fills. A window that fits is `GridFill::Insert`, cached as before;
    maps (`fetch_grid`) always insert. An `Insert` reader also waits for
    another's fill no longer than its deadline
    (`GridCache::get_or_insert_until`, #1399), then `DeadlineExceeded`, and
    starts no fill past it; the fill lands for later readers
    (`a_wait_for_another_grid_fill_ends_at_the_deadline`). Never insert an
    oversized window: it evicts its own fields, and the maps' grids,
    before any reuse. The grid
    cache is one shard (`new_single_shard_with_hot_allocation`) because
    `holds` plans residency: at 256 MiB a sharded cache is two 128 MiB
    halves, so six 0.1° fields that "fit" could all hash to one half and
    evict each other. An `Insert` window's fills are not kept
    (`ByteBoundedCache::keep`), so in a full cache only what the cold ring
    holds, about one 0.1° field, survives to the next query.
    A field read around the cache (`get_or_join`, or `decode_in_full` under a
    Bypass plan) counts in `grid_cache_bypass_total`, never as a miss
    (#1308).
- Jobs run on the dedicated query runtime with `block_in_place`, including
  synchronous cache-fill waits; never move storage calls to `spawn_blocking`.
  Direct off-runtime callers share one fallback runtime.
- Propagate the absolute EDR deadline to each job and its storage calls. Stop
  dispatching at expiry and drain running jobs before releasing query admission.
- Validate all coordinates and the complete points × times × levels × parameters
  value budget before fetching. Preserve point/time/level ordering regardless of
  job completion order, and sample missing fields as null for every point, except a field whose
  store kept refusing the read (`Unavailable`, #1355), which fails the query.
- Tests: `field_plan_tests.rs` (an oversized window in every query kind
  leaves the cache's entries and bytes as they were and answers bit for bit
  as with no cache or a large one; resident fields are reused; the message
  cache still fills; a fitting window repeats as hits; 16 concurrent GETs on
  the fixture grid) and `runtime::tests` (the concurrency per grid size).
- Run the ignored `position::tests::position_latency_replay` test with
  `--ignored --nocapture` to compare serial and planned batch reads over 120
  steps (16 at a time on the fixture grid), with 150 ms simulated per-read
  latency and the grid cache disabled. It checks equal samples and prints
  timings/bytes; wall-clock times are not CI gates.

## CCSDS point reads (#1300)

- Position queries (POINT, MULTIPOINT) sample template 5.42 fields through
  `point_index.rs` (`position_samples`): a per-message `ccsds::CcsdsIndex`
  (Section 5 coding, lattice, `MessageMetadata`, payload position, one `u32`
  bit offset per RSI of 4096 values: 1.2 KB at 0.25°, 6.5 KB at 0.1°) in a
  per-source `ByteBoundedCache` keyed by `MessageKey` like the message cache,
  single-flight builds. `point_index_cache_mb` (unset: 25 % of
  `message_cache_mb`, at least 16, see Complex packing point reads; `0` =
  off, the kill switch for comparing paths). The cache is one shard (#1302): CCSDS
  and 5.3 indexes share it.
- First read: one libaec decode with offsets enabled, streamed through a
  reused 16 Ki-sample buffer (as fast as a whole-field buffer), picking the
  query's samples on the way: through the last needed RSI for a message the
  message cache keeps (#1337), every RSI otherwise. Later reads decode each
  needed RSI from its
  start to the last needed sample. Never build a grid or insert into the grid
  cache here; a resident grid is used through `GridCache::get_untracked`.
- Grid-cache counters measure grid loads: a resident grid counts a hit, a
  full decode (the fallback below) a miss, as the full path would; a field
  read through the index counts nothing. Never count a lookup that loads no
  grid, or the hit and miss rates stop sizing the cache.
- Bit identity with `decode_message` + `bilinear_value` is the contract: the
  same libaec stream, `grib`'s `NonZeroSimplePackingDecoder` scaling op for
  op (`(R + raw as f32 × 2^E) × 10^-D`; zero bits `R × 10^-D`), and one
  interpolation, `Lattice::bilinear_at` + `Bilinear::interpolate`, which
  `DecodedGrid` uses too. Change sampling there, never in one path.
- `Lattice::bilinear` is the one lookup of an EDR longitude: it moves it
  into the grid's frame (`Lattice::lon_in_frame`, which the CRS:84 and
  EPSG:3857 map sampler shares), so a regional grid stored across the
  antimeridian (160..200°E) answers 170°W on every read path and in
  trajectories. Never call `lonlat_to_src_px` with a requester's raw
  longitude. `seam_tests.rs` pins positions, trajectories, areas and cubes.
- Readable: 5.42, bitmap indicator 255, template 3.0 scan mode 0, original
  field type 0, a byte layout `grib` reads alike (MSB, 24-bit samples in 3
  bytes, unsigned, no `AEC_PAD_RSI`), |E| ≤ 126. Template 5.3 goes to its
  own reader (#1302), never `Unsupported`. Else `Unsupported`: decoded
  in full from the same bytes (never a second GET), and the `ParameterKey`
  is marked unreadable until the catalog next publishes a snapshot: later
  fields of that run take `fetch_grid_by_entry` directly. `Invalid` (libaec
  error, short payload, offsets that do not match) also decodes in full from
  the same bytes, without marking: the full path's outcome, which may
  succeed (`grib` zero-fills a short payload). Deadlines stay fatal. Both
  fallbacks decode through the source's `reader::Undecodable`, as the full
  path does.
- Skipped when the plan would `Insert` into a grid cache and there is no
  message cache: the kept grid serves repeats with no request.
- Bytes come from `MessageCache::get_with` (admitted once the index build,
  the fallback decode or, for an evicted message with a warm index, the RSI
  decode succeeds) or one GET. Metadata and geometry come from the index's
  header and equal a decode's (`header_metadata_is_the_full_decode_metadata`).
- `ccsds/aec.rs` holds the crate's only `unsafe`, each with `SAFETY:`; check
  every length and offset before libaec. Never `aec_decode_range` (a buffer
  per call; before 1.1.8 it copied uninitialized memory on short input and
  leaked on error); `decode_rsi` seeks and decodes into the caller's buffer
  and requires every byte.
- `/metrics`: `grib_point_index_cache_{hits_total,misses_total,bytes,
  capacity_bytes}` and `grib_point_fields_total{collection,path}` (`partial`
  | `full`) per source.
- Tests: `ccsds/tests.rs`, `point_index_tests.rs`. Ignored, `--release
  --ignored --nocapture`, measurements only: `ccsds_files_are_bit_identical`
  (`MC_CCSDS_FILES=a:b`, every sample of every RSI, and the header metadata)
  and `point_index_replay` (`MC_CCSDS_REPLAY=file`, 41 steps);
  `repeated_forecast_latency_replay` compares the index on and off.
- Trajectory, area/radius and cube still decode in full. #1301: the index
  carries `payload_start` and the offsets; a partial index of the first m
  RSIs fails reads beyond them.

## Partial fetches (#1301)

- `FieldPlan::fetch`, one decision per query: a position query fetches only
  parts of its messages (`FieldFetch::Partial`) when the source has no
  message cache or the sum of its fields' `entry.length`, plus each
  message's cache overhead, exceeds `MessageCache::holds`; else whole,
  through the message cache, each fill kept for the next run. Other
  queries pass `None` (whole). No `entry.length` ⇒ whole. Partial bytes
  never enter the message cache; a resident message is used
  (`get_resident`: a hit, never a miss).
- Warm (`CcsdsIndex::covers`): ONE range GET, `rsi_bytes`, decoded by
  `sample_bytes` at the bit relative to the slice. Always one GET per
  field: multi-range returns the whole object and the ECMWF bucket 503s
  extra requests.
- Cold: ONE prefix GET from byte 0 to `predict_prefix` (≥ 4 KiB) from
  `PointIndex::sibling`: `Kin::SameRun` (+2 %), `OtherRun` (its layout's
  shape, +20 %), `OtherParameter` (linear in samples, +20 %). No index in
  the source yet ⇒ whole. `Header::parse_prefix` parses Sections 0–6 plus
  an empty 7 and 8 (grib rejects a truncated message); Section 7 must end
  the message at its indexed length.
- `Header::extend` decodes from the furthest known RSI start (or the first
  needed RSI) with offsets enabled, through the last needed RSI's end,
  merging RSI starts with `prior`'s (they must agree). Short ⇒ ONE
  continuation to max(sibling shape, `read_on_bits`: denser of the last 8
  RSIs' rate and the rest's average, ×1.6), or the message end past 80 %;
  still short ⇒ whole. The 1.6 is measured (the local files fell short by
  up to ×1.59 one RSI ahead).
- Beyond a partial index: one read-on GET from its furthest known start
  (`read_on`), never a longer prefix. libaec's offsets after a seek count
  from the byte after the sought one when the bit is mid-byte;
  `aec::decode_from` converts them. Tests compare every recorded start with
  a whole decode's, mid-byte starts included: keep them.
- Fallback to one whole GET (outside the message cache) on a header beyond
  the prefix, a short read, a mismatching index, a continuation still
  short. Unsupported in a prefix ⇒ fetch the rest, full decode, mark
  unreadable. Storage errors fail the field.
- Siblings are weak per (ParameterKey, run), pruned on catalog publish.
- `/metrics`: `grib_point_fetches_total` and `grib_point_fetch_bytes_total`
  `{collection, mode=whole|prefix|range|continuation}`.
- Tests: `ccsds/tests.rs` (`assert_partial_reads`), `point_fetch_tests.rs`
  (GETs and bytes over `TestStore`). Ignored, `--release --ignored
  --nocapture`: `ccsds_files_are_bit_identical` (now also partial reads,
  sibling accuracy, read-on shortfalls) and `point_fetch_replay`
  (`MC_CCSDS_REPLAY`, 41 steps × 2 runs).

## Complex packing point reads (#1302)

- Template 5.3, all of GFS 0.25°, reads through the same point index:
  `Index::Complex` beside `Index::Ccsds` in one cache, dispatched on Section
  5's template (`ccsds::data_template`). Decoder and index in `complex.rs`,
  the engine's reads in `point_index/complex_reads.rs`; `PointError`
  (`point_index.rs`) serves both.
- Every value is a running sum of all differences before it, so
  `ComplexIndex` keeps one 40 B `Checkpoint` per grid row: the decoder state
  before the row's first value (packed index, group, offset in it, the
  group's data bit, values seen, the last two undifferenced as `i64`). It
  also keeps the message's packed group descriptors (refs, widths, lengths):
  a row's three descriptor slices lie about 90 KB apart, so keeping them is
  what holds a warm read to ONE GET. 100–142 KB per GFS 0.25° message,
  measured with 28 B checkpoints (40 B add 8.7 KB on 721 rows), against
  1–6 KB for CCSDS; the weigher counts all of it. The descriptors dominate,
  so the size barely follows the message's: 13–20 % of a TMP message,
  20–23 % of a PRATE one, 18 % on average (48 real messages, #1333).
- The point-index cache is single shard (`new_single_shard`), so entries of
  1 KB to 142 KB share one budget. Sharded from a 4 KiB hint it was 64
  slices of 256 KiB and a window's indexes evicted each other;
  `point_index/tests.rs` pins 121 GFS-sized indexes resident in 16 MiB.
- Its size follows the message cache (#1333): `point_index_cache_mb` unset
  is 25 % of `message_cache_mb`, never below 16 MiB, which covers the
  largest ratio measured. Read the size through
  `GribConfig::effective_point_index_cache_mb`, never the raw `Option`; only
  `cache_plan::point_index_source` reads it, to name the plan source. A value
  set, `0` included, wins. At a fixed 16 MiB (about 145 GFS indexes) a warm
  query over 565 resident messages rebuilt 535–565 indexes at about 17 ms
  CPU each. Capacity fills only as positions are indexed; a CCSDS source
  uses a small part of it. The plan reports a derived size as
  `derived:[grib] message_cache_mb`, a set key as its key whatever the
  value. `point_index_tests.rs` pins 1024 MiB → room for the 115 KB index
  of every 0.81 MB message.
- Bit identity with `decode_message` is the contract: `grib`'s release-build
  integer arithmetic (wrapping), its missing values (management 1 and 2)
  and bitmap, `NonZeroSimplePackingDecoder` op for op, the shared
  `Bilinear`. The first values are unsigned and only the overall minimum is
  sign and magnitude (Data Template 7.3 note 4; wgrib2, g2c, ecCodes);
  values undifference in `i64`. `grib` before 0.20.1 read the first values
  signed and summed in `i32`, so a first value with its top bit set decoded
  to garbage (grib-rs PR 257); the reader follows the corrected decode.
  `synthetic_layouts_are_bit_identical` covers top-bit first values at
  every width.
- Readable: order 1 or 2, group splitting 1, extra descriptors of 1–4
  octets, descriptor and group widths ≤ 31 bits, |E| ≤ 126, bitmap indicator
  0 or 255, canonical scan. Else `Unsupported`. Corrupt or truncated bytes
  are `Invalid`, never a panic: `grib` panicked on a Section 7 shorter than
  its groups before 0.20.2, so keep
  `malformed_messages_fail_or_agree_with_the_full_decode`.
- What `grib` takes on trust is checked before it runs (#1325):
  - Sections: `ccsds::check_sections` runs before every whole-message parse
    (`ccsds::Header::parse`, `complex::Header::parse`, `decode_message`).
    From Section 1 on, sections must tile the message up to Section 8 by
    Section 0's total length, each at least 5 octets, Section 6 at least 6.
    `find_section7`, the prefix walk, keeps the same minimum.
  - Complex packing: `complex::check_section7` runs before `grib`'s decoder
    on templates 5.2 and 5.3, with the point reads' `Layout::new` and group
    walk (`Descriptors::find`), over the groups `grib` reads: every one
    through the group holding the last value, in full, none longer than
    the field. It also rejects order 255 and a group reference over 31
    bits.
  - Grid size: `reader::MAX_GRID_NODES` (64 M nodes, ten times a global
    0.1° grid) in `extract_grid_params`, so the full decode, the point
    readers' `lattice` and the header probes refuse a larger Section 3
    before anything is allocated for it. A decoded field of it is 256 MB.
    `catch_unwind` cannot catch an allocation failure: a size `grib`
    allocates from the message must be bounded before it runs.
  - Value count: `reader::check_data_section` runs
    `complex::check_encoded_count` on every template: Section 5's count
    fills the grid, one value per node, or per bit the bitmap sets (`grib`
    checks the bitmap only after decoding, and sizes CCSDS and run-length
    output by the count). The 5.3 point header shares it.
  - CCSDS coding: `ccsds::check_coding`, the point reads' own
    `Params::check_coding` (1 to 32 bits, block size 8, 16, 32 or 64, RSI
    1 to 4096, `AEC_RESTRICTED` only up to 4 bits) plus samples libaec
    writes as wide as `grib` reads them (`Params::writes_grib_width`).
    `grib` hands Section 5's coding to libaec unchecked, and libaec's
    decoder checks only the bits, taking the rest to be what its encoder
    writes. Never hand libaec other parameters, in a test either.
  - Run-length packing (5.200): `reader::check_run_lengths` walks the runs
    as `grib` expands them, before it allocates each whole, and refuses
    runs past or short of the field, widths outside 1 to 15 bits (what
    `grib`'s `u16` arithmetic and bit reader handle) and a maximum level
    past the width.
  - Any other panic in the full decode is caught (`catching_panics`) as an
    `Engine` error for that field, never a failed worker failing the whole
    query. The catch needs unwinding: a `panic = "abort"` profile would
    turn it off.
  - A failed decode is remembered: `reader::Undecodable`, per source, keyed
    by `MessageKey` like the message caches, holds each message whose full
    decode failed with its error and time (at most `MAX_UNDECODABLE`, 4096),
    and for `UNDECODABLE_RETRY_AFTER` `fetch_grid_by_entry`,
    `decode_in_full` and the pre-warm's `index_message` answer that error
    again with no fetch or decode. The first read after it decodes again:
    a success forgets the message, another failure renews the time and
    logs at debug, so a message that never decodes WARNs once. A map
    read-ahead's fill that does not decode is forgotten as it leaves the
    cache (`MessageCache::decoded` returns `true`): those bytes were no
    request's, and the next read fetches its own
    (`a_read_ahead_message_that_does_not_decode_is_fetched_again`). That
    costs one more decode per read-ahead fill at most, and the read-ahead
    plans a frame once per 5 minutes.
    `grib` 0.20.3's libaec backend calls `aec_decode_end` only after a
    successful decode, so each failed decode of a CCSDS payload keeps what
    libaec allocated for it; with the checks above, only libaec's data
    errors on a corrupt stream still end that way. A new
    full-decode call site goes through `Undecodable::decode`, never
    `decode_message` directly.
  - Tests: `a_section_7_shorter_than_its_groups_fails_the_full_decode` and
    `sections_shorter_than_grib_parses_are_invalid` assert the checks'
    errors, not the catch's. `the_full_decode_checks_the_coding_before_libaec`
    and `reader::tests::*_refused_before_the_decoder` assert each refusal
    and that `grib`'s decoder never ran (`reader::decoder_runs`, counted per
    parameter name: give each test its own);
    `a_message_that_did_not_decode_is_retried_after_the_retry_time` (maps,
    a payload fixed in place), its position twin and
    `a_message_that_failed_to_decode_is_retried_after_the_retry_time` the
    memory of failures, on the set's test clock (`Undecodable::advance`),
    never a sleep.
- Whole message: the first read of a message the message cache keeps
  decodes through the row after the last needed one (#1337); one read for
  a single field decodes every value once (about 5 ms against 16 ms for the
  full decode) and indexes every row. Later reads decode from the first
  needed row's checkpoint, about two rows.
- Partial reads follow the #1301 rules. Warm: ONE range GET
  (`ComplexIndex::span`), the start checkpoint's data through the last
  needed value's byte, 1.3–2.3 KB on GFS; rows past the index read on from
  the last indexed row. Cold: ONE prefix predicted from a sibling
  (`predict_prefix`: its share through the row after the last needed one,
  with the kin margin, else linear); the prefix's own descriptors give the
  exact end, so a short prefix takes ONE exact continuation. A prefix ending
  inside the descriptors reads on once to `Header::predict_end`, else whole.
- Bitmapped fields (SOILW and other land fields): only the bitmap, before
  Section 7, places the needed values, so every partial read is a prefix; a
  warm one runs through `prefix_bound`, the row after the last needed one
  from the checkpoints. A decode records that row's checkpoint when the
  bytes hold it (`decode_end`).
- Tests: `complex/tests.rs` (every value of `testdata/grib-gfs-complex` and
  of `test_support::Complex` layouts, partial reads, malformed input),
  `complex_fetch_tests.rs` (GETs and bytes), `point_index/tests.rs`.
  Ignored, `--release --ignored --nocapture`: `complex_files_are_bit_identical`
  (`MC_COMPLEX_FILES=a:b`); `point_fetch_replay` takes 5.3 files too.

## Cold indexes through the points (#1337)

- `Reach` (`point_index.rs`) says how far a whole message's index is built.
  `Reach::Points` applies to a message the compressed-message cache keeps
  (a `get_with` fill or hit, `get_resident`): CCSDS decodes through the
  last needed RSI (`ccsds::Header::index_to`, `Header::extend` over the
  whole message), 5.3 through the row after the last needed one
  (`complex::Header::index_to`, `ComplexIndex::read_message`). At 60°N that
  is 11 % of the complete build on the committed 0.25° IFS field and 18 %
  on the 1° GFS one; the ignored `*_files_are_bit_identical` print it. A
  later point past the index extends it from the cached bytes: CPU only, an
  index miss, never a GET while the message is resident. An evicted
  message's partial index takes the #1301 read-on path, unchanged.
- `Reach::Full` applies to the pre-warm's `index_message`, whatever
  `field.coords` holds (its points are unknown; it also completes a cached
  partial index), and to whole bytes read for one field alone (no message
  cache, the Partial plan's whole fallback, an unsupported layout). No
  cache keeps those, so an extension would cost a GET, and a complete index
  keeps the #1301 exact ranges and same-run (+2 %) predictions. Never pass
  empty coords to mean "complete".
- Bytes are admitted once the partial decode succeeds. RSIs or rows past
  the last needed one are not decoded, so not checked, as in a prefix read:
  a corrupt tail answers points before it, and a point in it falls back to
  the full decode of the same bytes.
- Every index of a message is a prefix of the complete one, so the longer
  has all the shorter has. `store_ccsds` / `store_complex` replace if
  longer under the `stores` mutex: concurrent extenders both decode and the
  longer stays; an insert re-weighs the entry
  (`concurrent_extensions_keep_the_index_reaching_furthest`).
  `note_sibling` likewise keeps the sibling reaching further, so a complete
  pre-warmed index is not replaced by a query's partial one.
- Parse the header before `get_or_insert_with`: an unsupported layout must
  count no index miss (`other_packings_are_read_once_then_decoded_directly`).
- 5.3 `decode_nodes` runs to the start of the row after the last needed
  node's, masked or not, when the bytes hold it, so the index `reaches` its
  points. Points whose every node the bitmap masks decode nothing and index
  no row: their repeats count misses.
- Siblings built this way reach only their query's points: a later
  Partial-plan read further south predicts its prefix linearly (×1.2)
  until an index reaching there is noted.
- Tests: `assert_whole_reads` in `ccsds/tests.rs` and `complex/tests.rs`,
  `point_fetch_tests::cached_messages_index_their_points_and_extend_without_a_get`
  and `indexing_a_message_for_the_prewarm_completes_its_index`,
  `complex_fetch_tests::whole_messages_read_through_the_index_bit_for_bit`.

## Trajectory queries (#926)

- `trajectory.rs` selects the run (an M path's samples snap to the nearest
  step, so its run is `covering_run` of its first time, as a map's is,
  among the runs with the named parameters first, #1026),
  steps, levels and parameters with the position
  query's helpers (`resolve_run`, `position_parameters`, `selected_levels`)
  and leaves the path, time/level rules and layout to
  `ds_core::trajectory::TrajectoryPlan`. Densify at the published
  representative geometry's spacing (`RasterInfo` extent / grid cells;
  0.1° before the probe has run).
- One `run_field_jobs` job per (parameter, planned field = step × level),
  under the query's `FieldPlan`:
  fetch/decode once, sample every point that reads it with the position
  query's `bilinear_value` + display conversion. Missing or unreadable
  fields stay null. Deadlines stay fatal, and so does a field whose store
  kept refusing the read (`Unavailable`, #1355): position and trajectory
  fail with a 503 rather than answer nulls a client would take as data.
  Never a job per sample.
- Z snaps to the run's available levels (`catalog.levels`), so a Z path
  never asks for a level the run lacks; `z` stays exact, like position.

## Area and radius queries

- Reuse the first geometry field's values even when the decoded cache is
  disabled. Select its axes without extracting values, check the combined
  output and mask budgets, then sample and release the grid before loading
  remaining fields.
- Use `runtime::run_field_jobs`, shared with positions, for the query's
  `FieldPlan` (4–16 parameter/level jobs per admitted query, the bypass rule
  of Position queries). It is a thin wrapper over
  `ds_executor::field_jobs::run_field_jobs` (moved there for engine-netcdf,
  #1067) with the GRIB I/O runtime as the off-runtime fallback. Keep deadline
  propagation, blocking cache waits and drain-on-error behavior in that
  shared scheduler. Area read failures
  are fatal; ordinary position field failures remain null samples, but
  `Unavailable` fails a position query too (#1355).
- Workers return small masked/converted subsets into fixed
  step/parameter/level slots. Preserve requested level order and missing upper-air nulls regardless
  of completion order. Validate grid axes before extracting each subset.
- Radius delegates to the same area path via the default EDR trait method.
- `bbox_subset` rounds out to the nodes enclosing the polygon's bbox; the
  shared `QueryPolygon::mask_native_cells` nulls the nodes outside the
  polygon: for a rectangle those whose cell, half a spacing either side,
  misses it (#966), for any other polygon those centred outside it (#671).
  Pass the native spacing: a bbox clamped at a regional grid's edge leaves
  a lone node, whose cell only the spacing sizes. A rectangle no cell meets
  is a 404, as is any polygon off the grid's cells (`CachedGrid::holds_cell`
  through `ds_core::footprint`, #809); `west > east` is a 400. The vertex
  fallback never applies to a rectangle. A position or trajectory wholly
  outside `GribEngine::in_area` is a 404 before any read. Keep
  `bbox_subset` enclosing (and `extract_bbox` with it): the cube trims its
  own axes from it instead.
- Section 3 angles convert with one division by the subdivisions, last
  (`units × basic / subdivisions`; microdegrees: `units / 1e6`), never a
  multiply by a precomputed 1e-6: 100 000 × 1e-6 is one ulp below 0.1 and
  added a null column and row to every 0.1° area (#1342). `bbox_subset`
  snaps a grid position within 1e-6 of a cell onto its node before
  `floor`/`ceil` (`snap_to_node`, the wrap modulus too), since node-aligned
  edges drift even with an exact increment, and emits axis nodes through
  `node_coordinate` (the f64 nearest the whole microdegree: `19.9`, never
  `19.900000000000006`). `cache::tests::bbox_edges_on_nodes_keep_exactly_those_nodes`
  and `seam_box_columns_are_pinned_on_global_grids` pin both.
- On a regional grid with a node at or past 180° `bbox_subset` also takes the
  columns one turn past the bbox, each column once: a bbox wholly east of
  the antimeridian finds its cells. A bbox meeting both sides with no
  column missing between them, −180..180 above all, takes the grid whole in
  its own longitudes (160..200), so the `x` axis is even and ascending; the
  requester's would step 320° over the part of the world the grid lacks, and
  a client drawing cells halfway to their neighbours would smear the edges
  across it. Only a bbox that leaves out the grid's middle has two runs, in
  the requester's longitudes (`GridSubset::x_runs`; a rectangle masks each
  run alone, since footprints reach halfway to a neighbour). The cube's axis
  test therefore also looks one turn back. Both are the axes
  `ds_core::geo::ascending_longitudes` gives every engine (#1679), which
  `seam_tests.rs` asserts. A bbox that itself crosses
  (`west > east`) is still a 400 (#667).
- Steps come from `grid_steps`: no datetime is the run's last step, an
  instant its exact step, an interval every step inside it. They are always
  a `t` axis, one step included (`[t, z, y, x]` like cube, `[t, y, x]`
  without levels, #1412).
  The values budget counts steps × levels. A parameter some steps lack
  (an aggregate at the analysis step) is null there; one no step has is
  the canonical-level 400 when named, null when defaulted.
- Run `cargo test -p engine-grib area::tests::area_latency_replay -- --ignored
  --nocapture` for a 32-field replay with simulated 150 ms GET latency and no
  decoded cache. It compares serial storage with four concurrent reads, checks
  equal outputs/bytes and prints timings without CI timing thresholds.

## Cube queries

- `query_cube` (#925, `cube.rs`) is offered only by the pressure and
  model-level views (`supported_query_types` adds `cube` when
  `vertical_kind()` is set). Output shape is always `[t, z, y, x]`.
- Steps: `resolve_run` + `grid_steps`, the area query's: no datetime the
  run's last step, an instant its exact step, an interval every step of
  the run inside it. Levels are
  `selected_levels` (exact); parameters default to every key of the view.
- Check `check_cube_budget` before I/O with the known dimensions (both
  horizontal resolutions given ⇒ the full check), then again after the
  first field supplies the geometry, before allocating output or fetching
  another field. The first field's values are reused, like area.
- Remaining fields go through `runtime::run_field_jobs` (the query's `FieldPlan`);
  workers return the resampled `ny × nx` plane only. Skip levels no
  `resolution-z` position samples. Every field must have the first field's
  native subset axes, else the "different grid" 400.
- Resampling is `DecodedGrid::sample_subset` over nearest-index maps from
  `ds_core::cube::nearest_indices` (half a native cell of tolerance, so a
  position off a regional grid is null), reading the decoded grid in place.
  On a 360° grid an x position that misses retries one turn away, so the
  180° column of a global bbox samples −180°.
- At the native resolution the axes keep only the subset's nodes whose
  cell, half a spacing either side, intersects the bbox (`axis_map`; EDR
  1.2 `/req/edr/rc-bbox-response-cube` A, #966), the same rule as the area
  rectangle mask. The cells tile the grid, so a bbox between two nodes
  keeps the cell it lies in; none is a bbox off the grid.
- `west > east` bboxes are a 400 before any I/O (#667); a bbox off the grid
  is `LocationNotFound` (404).

## Wind components (#897)

- `ds_core::derive::Derived` (wired in `server/src/admin.rs`) derives
  speed and direction from u/v pairs, geopotential height from `z`
  (0/3/4) where the view has no `gh` (0/3/5) at that level (#948), and
  relative humidity and dew point from 0/0/0 with 0/0/6, 0/1/1 or, on a
  pressure view, 0/1/0 (#898); this engine only reports facts
  (`WindSource`: triple, level, served unit for every parameter, and
  `vertical` = the view's `vertical_kind()`, whose level a humidity from
  `q` reads as its pressure). Never compute a derived field here.
  `geopotential_tests` pins z in m² s⁻², `gh` = z / g₀ on EDR and the map,
  the skip when `gh` exists, and a single-level `z`'s terrain height;
  `moisture_tests` pins `2t`/`2d` → `2r`, a pressure view's `t`/`q` → `r`
  and `dpt` per level, and no second `RH`/`DPT` or single-level `SPFH`.
- Read GRIB2 flag table 3.3 bit 5 (`0x08`, Section 3 octet 55) from **every**
  message, in both the header probe (`metadata::read_metadata`) and the
  decode (`reader::uv_frame`), into `MessageMetadata::uv_frame` /
  `DecodedGrid::uv_frame` and the per-key `ParamMetadata` (with the triple).
  A key not yet probed reports `VectorFrame::Unknown`: speed only until its
  header is read, then direction too.
- `discovery::build_wind_facts` builds each view's `WindFacts` with its
  `RasterInfo` (`refresh_discovery`), so `wind_facts()` is an `Arc` clone.
  Single-level views give each parameter its canonical level identity
  (`hag:10`, `sfc`) and label; pressure/model views none (a request's `z`
  reads both components at that level). The canonical level of the newest
  run that has the parameter (`Catalog::advertised_keys`) is the pairing
  basis, so a component only an older run still has pairs (#1026). A
  derived speed's run is `resolve_parameters_reference_time` over u and v,
  through `select_run_step`: the run whose steps carry both, never the new
  run's u with the old run's v.
- The grid is reported `GridAxes::NorthAligned` because only Template 3.0
  decodes, and 3.101 onto such a grid. A rotated or projected template must report its own axes there,
  `GridAxes::of(&crs)`, or grid-relative components would silently pass as
  earth-relative. With that, a bit-5 grid-relative pair on a Lambert or
  polar stereographic template gets its direction turned to true north by
  the shared wrapper (`ds_core::geo::Convergence`, #897) with no other
  engine change.
- GRIB1 (code table 7, same bit) is not read: the engine is GRIB2 only.
- `wind_tests::derived_matches_native_arpege_speed_and_direction_over_the_domain`
  is the frame check against real data: `testdata/grib-arpege-wind` (13 KB,
  Météo-France ARPEGE 10 m u/v plus native 10si/10wdir, every 20th node of
  the 0.1° Europe grid; provenance in its README) served once as published
  and once as components only (`parameters = ["10u", "10v"]`). Derived and
  native agree within 0.02 m/s and 0.5° over the domain.
- Code Table 4.2 now has 0/2/0 wind direction (`°`) and 0/2/1 wind speed
  (`m s-1`), so native speeds and directions carry units.

## Discovery snapshots

- Publish `RasterInfo` snapshots after catalog changes and successful header/decoded
  metadata fills. `raster_info_shared` must only clone an Arc; Maps/Tiles/WMS use it.
- Precompute the sorted valid-time union during catalog publication. Geometry
  comes from one latest-run representative per view, with missing probes sharing
  the 32-message budget. Deduplicate parameter/geometry probes by source+offset.
- Keep only current representative geometries (including known unsupported ones);
  retry read failures. Never borrow another family's grid or advertise global
  bounds without a header. Native cells count intervals between GRIB nodes,
  including a cyclic closing cell, excluding duplicate seam nodes.
