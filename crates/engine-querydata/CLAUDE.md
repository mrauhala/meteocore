# engine-querydata crate — Claude Instructions

FMI QueryData (`.sqd`) binary-format engine. Memory-mapped file access via
`memmap2`. Read the root `CLAUDE.md` first (poll loop on the background
runtime).

- **Multi-parameter:** exposes all parameters from the file; `wms_parameter`
  config (name / short name / ID) selects which to render, reported by its
  map name.
- **Model runs (#337):** polls the directory and retains the most recent
  `max_runs` `.sqd` files as model runs, keyed by each file's **origin
  (analysis) time** (`RunSet: BTreeMap<DateTime<Utc>, _>`), atomically
  swapped via `ArcSwap`. Already-loaded files are reused on poll (not
  re-parsed) while their size, mtime and inode are the ones they were
  mapped with (`QueryData::is_version`); a changed file is loaded again. Each run is an EDR instance / `RasterInfo.reference_times`
  entry; the latest run is the default for un-pinned queries. Implements the
  shared `ds_core::instances` contract (root CLAUDE.md).
  `RunSet::new` builds the set's wind facts and its `RasterInfo` (#1485),
  so `raster_info_shared` is an `Arc` clone and swaps with the runs; a new
  `RunSet` goes through it, never a struct literal.
  `list_sqd_files` skips temporary names (`ds_core::temp_files::is_temporary`):
  a publisher writes `.name.sqd` and renames it, and parsing it mid-write
  logged a spurious ERROR and read up to 1 GB (#1009).
- **Mapped files must be replaced by rename.** A run is a shared memory
  map (`parse.rs`): reading a mapped page past the end of a file cut in
  place raises SIGBUS, which no bounds check catches. Every value read
  goes through `select_readable`, whose `QueryData::check_length` compares
  the length of the open handle (one `fstat`) with the mapping's and
  answers 503 (`ResourceExhausted`, one WARN per run) when it is shorter.
  That narrows the window to a cut during a request's reads; it does not
  close it. Only reading without a mapping would, and the layout makes
  that costly: a positional read per value is about 400× a mapped read
  (measured on the MEPS fixture: 88 ms against 0.22 ms for one 256² tile's
  262 144 values), and a resident copy costs each retained run's file size
  in memory or disk. `MAP_PRIVATE` does not help: truncation unmaps private
  pages too.
- **`.sqd.gz`, `.sqd.bz2` (#39):** `QueryData::open` unpacks one (`Packing`) into an unlinked
  `tempfile::tempfile()` (`MAX_UNPACKED_BYTES`, the magic checked first) and
  maps that. `FileVersion` is the compressed file's, `check_length` reads
  the unpacked one. A compressed file whose content fails to load goes in
  `Refused` at its version: without it every poll would unpack it again. A
  failed read or a full temporary directory is not remembered
  (`QueryDataError::is_in_the_file`). Loading runs on the poll loop, never a
  request. `list_sqd_files` keeps one form per run: plain,
  then gzip, then bzip2. bzip2 stays on the crate's default pure-Rust
  backend, whose licence `deny.toml` allows for it.
- **One level per collection (#41):** `level` names it by the file's own
  value (`f32` compare, first match), else the first. It is resolved per
  file at load into `QueryData::level`, which `sample_grid_bilinear` reads
  itself: no caller passes a level, so no query can read another. A file
  without it is unloadable (`NoLevel`, naming its levels). There is no
  `RasterInfo.vertical`. The wind and humidity facts state no level either,
  since every parameter is on the served one.
- **Grids:** WGS84, Rotated Lat-Lon, Stereographic, Lambert Conformal Conic
  (MEPS: tangent cone, `lat1 == lat2`). `GridInfo::new` derives the
  GeoTransform once; per-pixel code reads it, never re-projects corners.
  It samples the WGS84 extents once too (`lonlat_extent`, `bbox`, from
  `bbox_with_poles`: a held pole at every longitude, `west > east` across
  the antimeridian, #1194); the
  per-request metadata reads them, never re-projects edges (#881).
- **Antimeridian (#882):** newbase writes a lat/lon area across it with the
  east corner past 180° (`170`, `190`; `qdpoint` answers both sides of that
  form only). `GridInfo::new` moves a wrapped east corner (`-170`) a turn
  east, so the cell width is always positive. `lonlat_extent` is the corner
  points through `ds_core::geo::grid_extent` (`west > east`), a global
  grid's −180…180. A point goes to the grid through `source().position`
  and is read by `sample_grid_bilinear`, which is
  `SourceGrid::sample_cells` over the memory map: they place the longitude
  in the grid's own turn, a Lambert grid's within half a turn of its centre.
  Never project a longitude with `Crs::forward` directly here. Not handled:
  a rotated lat/lon area across its own ±180° meridian.
  `engine/antimeridian_tests.rs`.
- **Corner gotchas (`GridInfo::new`):** the stored corners are grid-point
  *centres* (spacing = span / (n − 1)). A lat/lon area starts at its first
  stored corner even when that is the north edge (ECMWF Kenya). A projected
  area starts at the south-west corner of its projected rectangle whichever
  two corners it stores — MEPS stores the NW and SE ones — so the projected
  corners are min/max-normalised. Both orientations are pinned against the
  fixtures' geography (`grid_lonlat_corners`, `meps_rows_run_south_to_north`);
  a corner-coordinate test alone cannot catch a flipped row order.
- The LCC `radius` line (e.g. 6371220 m) becomes `Crs::LambertConformalConic
  { radius: Some(r) }`: the grid is defined on that sphere, and projecting it
  on WGS84 misplaced the full MEPS interior by ~1.2 km mean (#800). The
  stored corners have only six significant digits, so corner anchoring lands
  within ~5 m of the file's world rect — pinned in `parse_meps_lcc`. A
  record without a usable radius is a parse error, never WGS84 (#1243).
- **Earth figures follow newbase master (#1243), never its unmerged
  `WGS84` branch** (which reads legacy records with `+datum=WGS84`). A
  stereographic record states no figure: `newbase_stereographic` puts it
  on `kRearth`, the 6 371 220 m sphere (`NEWBASE_EARTH_RADIUS`), with
  `k0 = (1 + sin trueLat) / 2` (master's `itsTrueLatScaleFactor`), so its
  projected metres equal the world rect newbase stores to < 1 mm — pinned
  in `stereographic_areas_are_on_newbase_sphere` with two qdtools records
  (WGS84 misses by km). Lat/lon and rotated areas: master's `kRearth`
  only scales world metres, unused here. When adding an area type, take
  the figure master's `NFmi*Area` computes on and check it against a
  record's stored world rect.
- The render path projected per node (every source but a lat/lon grid
  under CRS:84 / Web Mercator) takes the shared sampler's map (#1190):
  `GridInfo::source` is a `ds_core::resample::SourceGrid` built once at
  load, and a render samples the memory map at
  `source().output_map_quiet(..).position(ox, oy)`, checking the request
  deadline per row, and logs `capped_error()` through `tracing`. The map's
  rules are ds-core's: a projected grid's longitudes within half a turn of
  its centre (`Lcc::forward` is not periodic, θ = n·Δλ, #1114), its
  footprint window, no grid when the footprint misses the image (#1129);
  a lat/lon grid's map periodic in longitude, so EPSG:3035's 170°W cut and
  the pole stay registered (#1188, #323). `sample_grid_bilinear` keeps the
  sampler's rules on the memory map, a global grid's columns wrapping
  (`SourceGrid::global_period`) on every path, EDR included.
  `engine/sampler_tests.rs` pins the render to `SourceGrid::render_f32`
  value for value, world copies and the seam box included. The engine does
  not render through `render_f32` because QueryData's param → location →
  level → time layout strides one field by levels × times, so a decoded
  `&[f32]` field would cost a full-field strided read per tile.
- A global lat/lon grid on a tile holding a pole meets its map's budget by
  splitting only the cells around the pole, down to a pixel: beside the
  pole the bilinear column map converges only linearly. About 37 k
  projections per 256 px tile where refining the whole grid took 1.49 M
  (#1195); the cost is `ProjectionGrid`'s, shared by engine-grib and every
  `SourceGrid` (see `engine/global_tests.rs`).
- EDR position queries and map rendering use bilinear interpolation. EDR area (and radius via the shared default) returns a
  CRS84 `Grid` over the polygon bbox at native resolution while it fits
  the 1M-value budget across time × cells × parameters, evenly coarser past
  it (`QueryPolygon::fit_grid` in ds-core, #671, #1436), every cell
  bilinearly interpolated and cells outside the polygon masked to null.
  Cells are placed exactly (`world_to_grid_px`, one forward transform per
  cell on a projected grid) up to `ds_core::feature::MAX_EXACT_AREA_CELLS`
  (256², the old cap, so those answers are unchanged); a larger projected
  grid's go through the map's coarse `output_map_quiet` (Critical Rule 5),
  within its 0.2-pixel budget. The selected steps are
  always a `t` axis, one included: `[t, y, x]` (#1412).
- EDR trajectory (#926): the path, time rules and layout come from
  `ds_core::trajectory::TrajectoryPlan`, densified at the area query's mean
  cell size (`lonlat_extent` / grid dims). Each sample is projected once
  (`world_to_grid_px`) and reused for every parameter and step, then
  `sample_grid_bilinear` — the position query's own interpolation. The run
  is memory mapped, so there is no I/O to group. No vertical axis: a Z
  coordinate is ignored.
- Missing-value sentinel: `32700.0`.
- **Units (#1211):** a `.sqd` descriptor has no unit string; the FMI newbase
  parameter number fixes it. `src/units.rs` is the one table (number → unit),
  each entry sourced from FMI code (newbase `NFmiTotalWind`, smartmet-qdtools
  nctoqd `apply_unit_conversion` and gribtoqd `cnf/grib.conf`; newbase itself
  keeps no unit table). Values are stored in these units: never convert. A
  number not in the table reports `""`, never a unit guessed from a name;
  Max/MinTemperature (5/6) stay out because gribtoqd copies DWD Kelvin
  into them unconverted (`grib.conf` `121;5`, `122;6`), and
  PrecipitationRate (49) because FMI's converters write it in both mm/h
  and kg m-2 s-1. Every unit-reporting path reads it: EDR descriptions
  (`description()`), `RasterInfo.parameters`/`unit`, and `wind_facts`
  (derived speed takes the components' `m s-1`).
- **Names (#1215):** the map APIs name a parameter by the short name in
  parentheses at the end of its descriptor (`2t` for
  `2 Metre Temperature (2t)`, `map_name`), and so does `RasterInfo.parameter`,
  so the root layer draws `{collection}/{default}`'s style (#1161). EDR
  advertises the full descriptor (`get_parameters`, descriptions) and
  `select_parameters` also takes the short name as its alias on every query
  type, descriptor first (the map's `param_index_by_name` order), keying the
  coverage by the name asked for: WMS GetFeatureInfo asks for the map name.
  Both names of one parameter are two ranges, which `DerivedWind` relies on
  (it asks for components by descriptor). Errors stay the shared
  `ds_core::edr_engine::select_parameters` 400.
- **Header text (#1251):** newbase writes header strings as 8-bit text,
  ISO-8859-1 in FMI's files (`Lämpötila` = `4c e4 6d 70 f6 74 69 6c 61`).
  Every string the parser reads goes through `parse::header_text`: UTF-8
  when valid, else ISO-8859-1. Never decode a header string as strict
  UTF-8: one Latin-1 byte failed the whole file before any grid was read.
- **Wind (#897):** `wind_facts` reports each parameter's FMI number and both
  names, built with the run set. `ds_core::wind` pairs `kFmiWindUMS` /
  `kFmiWindVMS` (23/24), or vocabulary short names, into `WindSpeedMS` (or
  e.g. `10si`), plus `WindDirection` where the frame allows. The format
  carries **no u/v frame flag** (not in the header, the parameter
  descriptors or the area classes), so the frame is FMI newbase's
  convention: **u/v are relative to the data's own grid**
  (`VectorFrame::Grid`). Its basis is smartmet-library-newbase
  `newbase/NFmiFastQueryInfo.cpp`, `NFmiFastQueryInfo::DoWindComponentFix`:
  reprojecting `kFmiWindUMS`/`kFmiWindVMS` onto another grid, it turns them
  by the difference of the two areas' `NFmiArea::TrueNorthAzimuth`
  (`GridValues`/`PressureValues`/`HeightValues` with `relative_uv`).
  `gribtoqd` copies GRIB components without reading their flag. On a
  lat/lon area grid-relative is earth-relative: speed and direction. On
  LCC, stereographic and rotated lat/lon areas (`GridAxes::Rotated`, built
  by `GridAxes::of(&area.crs)` with the area's convergence) the direction
  is each value's components turned to true north by the convergence at
  its position, as `DoWindComponentFix` turns them by `TrueNorthAzimuth`
  (`wind_tests::fmi_components_on_lcc_are_turned_to_true_north`).
- **Humidity (#898):** `wind_facts` also sets `fmi_param` for 4
  (Temperature, °C), 10 (DewPoint, °C) and 13 (Humidity, %), and only
  for those and the wind numbers, so a vocabulary name still pairs a
  parameter without one. `ds_core::moisture` pairs them by number and
  names the result in the temperature's vocabulary (`Humidity`/`DewPoint`,
  or `2r`/`2d` for `2t`); `engine/moisture_tests.rs`.
- Config: `wms_parameter`, `poll_interval_secs` (default 30), `max_runs`
  (default 4; set 1 for latest-only).
- **Header counts:** every list count is checked by
  `TextReader::check_count` against the rest of the file (at the format's
  fewest bytes per entry) and against `MAX_LIST_ENTRIES` (65 536) or
  `MAX_TIME_STEPS` (1 048 576), before anything is allocated. A time bag's
  step count is checked the same way and needs a positive step.
  Sub-parameters nest at most `MAX_PARAM_NESTING` (4) levels. A refused
  file is `QueryDataError::HeaderCount` or `Parse`, logged at ERROR and
  skipped.
