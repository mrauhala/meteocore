# engine-nowcast crate — Claude Instructions

Radar nowcasting: motion-extrapolated frames from another collection's
raster data, served with TIME values in the future (epic #519). Read the
root `CLAUDE.md` first — Critical Rules 5–7 apply, and this engine is the
reason `MapEngine::resolve_reference_time` exists (#521).

## Architecture: a DERIVED collection

- The engine wraps an `Arc<dyn MapEngine>` of its **source** collection
  (`[collections.nowcast] source = "<id>"`). `server/src/admin.rs` wires it
  in a **second pass** after all base engines exist; nowcast-of-nowcast is
  rejected at load. The source must have at least one of wms/maps/tiles in
  its `apis` (that's the registry the lookup snapshots).
- Poll loop (background runtime, both boot and reload paths — #442 lesson)
  watches the source's `raster_info().times`; each new latest frame triggers
  a **generation**: fetch the last frames at the source's native cell count
  on a regular WGS84 grid, estimate motion, advect the analysis frame
  `horizon` far at `step` spacing (default: source cadence).
- The algorithm modules (`motion`, `advect`, `skill`) are dependency-free
  pure functions — keep them that way; the engine module owns all I/O and
  state. `examples/skill_spike.rs` is the phase-0 hindcast harness
  (extrapolation must beat persistence; see #520 for the gate results).

## Cache-correctness contracts (do not weaken)

- **Every generation is a model run** (`reference_time` = the source anchor
  frame). `RasterInfo.reference_times` is populated and
  `resolve_reference_time` is overridden — this is LOAD-BEARING: the no-TTL
  rendered/meta caches key the run axis on it, and a nowcast rewrites all
  future valid times every ~5 minutes (#521).
- `resolve_time`, `resolve_reference_time`, and `get_raster_tile` share
  `select_generation` + `select_time` (#507/#521 — one selection
  implementation, cannot drift).

## A generation fails, it never stops the loop (#1616)

- Degenerate source input is an `Err` from `generate`, checked before it is
  used: an extent without area or across the antimeridian and an empty grid
  (`GridGeom::working`), a buffer that is not width × height
  (`fetch_frame`). `Grid::new` and `working_grid_size` still assert; never
  hand them unchecked source values.
- A panic is counted as a failure too (`CountPanic`), but caught only by
  `ds_poll::supervise`, which degrades `/health` and restarts the loop. No
  `catch_unwind` here.
- `degraded_reason` degrades `/health` from three failures in a row until a
  generation succeeds. Its text is public: never the error itself.
- Under an explicit `step`, `motion_history` leaves out a source frame
  closer than `step / 16` to the next one, which bounds a lead at
  `MAX_STEPS_PER_LEAD` (64) integration steps per pixel; a source with no
  frame far enough before its newest fails the generation.
- `check_running()` stands before each expensive stage (each source read,
  motion, segmentation, tracking, the lightning read, each lead) and before
  publishing. A new stage gets one. An abandoned generation publishes
  nothing and is no failure.
- `MatchCost::cost` returns finite costs only and `hungarian` ends on any
  input: a NaN once made it loop forever.

## Rendering & storage

- Internal frames live on a **regular WGS84 grid** (source native cell
  count, halved to fit `max_pixels`, default 4 Mpx), so the output→source
  map is affine; Projected output goes through `ProjectionGrid` +
  `footprint_pixel_window` exactly like engine-zarr. Sampling is
  nearest-neighbour (raw values; discrete radar palettes + PNG8 survive).
- A `RasterValues::U8` source with a nodata byte stays raw bytes end to end
  (1 B/px; `advect_u8` moves bytes); anything else falls back to f32
  (4 B/px — the FMI S3 COG path lands here until #475-style typed paths).
  A `RasterValues::F32` source (GRIB) is taken over in place, its sentinel
  rewritten to NaN; output frames are still boxed to `F64` (follow-up).
- Motion is estimated on a coarsened grid sized so the physical search
  window (40 m/s × source interval) fits `TARGET_SEARCH_PX` (48 — keeps
  typical kilometre-scale working grids uncoarsened), then the field is scaled back —
  deliberate scale handling; do NOT rely on the pixel budget to do this
  implicitly.
- **Motion stabilization (#524 part 1)** — two mechanisms against the
  rubber-band animation artifact (single-pair block matching re-reads
  convective growth/decay as motion noise every generation):
  1. multi-pair estimation: every consecutive history pair contributes
     measurements (scaled to the last interval's unit), averaged per
     block, then ONE shared outlier/fill/smooth pass;
  2. temporal EMA with the previous generation's field
     (`Generation.field`, weights `EMA_ALPHA_MEASURED = 0.7` /
     `EMA_ALPHA_FILLED = 0.4`; auto-skipped when the block grid changes).
  Weakening either brings the between-generation oscillation back —
  verify with an animation loop, not stills.
- **Estimator refinements (#651)**, each gated on `skill_spike`:
  - Per-axis 3-point parabolic fit on the SAD surface, clamped to ±0.5 px.
    SAD is V-shaped, not parabolic, and per-axis fitting ignores the cross
    term, so textured echo keeps ~0.2–0.3 px of bias; a 2-D quadratic fit
    was measured and was no better.
  - Measured vectors are never box-smoothed; smoothing touches filled
    blocks only. That only pays together with the sub-pixel fit — without
    it, unsmoothed integer vectors cost 35 dBZ skill on `testdata/radar`.
  - The outlier gate is local: median/MAD of the 30 nearest measured blocks
    (`outlier_neighbours`), 2 px floor. Near-neutral on the fixtures; it
    exists so a differently steered region survives.
  - Clamping sub-`min_echo` pixels before matching was measured and NOT
    shipped: worse on every fixture, as weak echo carries motion too.
    Clamping at 0 dBZ was mixed.

## Memory sizing (retention multiplies!)

Resident bytes ≈ `max_pixels × ((leads + 1) × max_generations + 4) × bytes/px`
(1 B/px for the U8 path, 4 B/px for the f32 fallback; the `+ 4` is the
fixed-lead skill ring, below). At the defaults
(4 Mpx, 24 leads, 6 generations) that is ~600 MB per U8 collection and
~2.4 GB for an f32-fallback source — PVOL-max_files territory (#493).
Old generations are read only by an explicit pin — WMS `DIM_REFERENCE_TIME`
or an EDR instance (the #661 motion field, ~30 KB per generation, is the
first product that makes deep retention cheap to WANT; the frames are what
make it expensive to HAVE). Until the generation-thinning follow-up in #523
(full frames only for the latest generation), set `max_generations = 2`
in production configs.

`frame_bytes()` is that formula measured from the frame buffers'
capacities, ring included, set when a generation is swapped in, exported as
`nowcast_frame_bytes` (#1307). `tests/heap_gauges.rs` checks it against a
counting allocator.

## Verification (V2.1, #542)

- `objects` module = dependency-free 2D cell segmentation (threshold
  contour, 8-connected, min-area), Hungarian centroid matching with a
  distance gate, growing/decaying classification by volume-proxy change —
  the Ritvanen et al. (GMD 2025) object framework. `skill_spike` prints the
  object CSI-by-lead table (overall + per class + centroid error) next to
  the pixel table; every v2 quality change gates on BOTH.
- **The verifier's growth label and the live `volume_trend` are independent
  by contract (#654).** `objects::classify_growth` compares two frames, with
  no memory or deadband, and counts equal volumes as growing;
  `cells2d::volume_trend` holds its verdict inside an anchored deadband (see
  "Severity and trend hysteresis"). They may disagree on the same cell, and
  that is intended: a verifier must not depend on the logic it scores, and a
  tracker change must not move the strata of earlier runs. Never share code
  between them or make one follow the other. Pinned by
  `verifier_and_live_growth_labels_differ_by_contract` (`cells2d` tests).
- Each generation scores the previous one's lead-1 prediction against the
  fresh analysis (pixel CSI at `min_echo`) and the persistence baseline —
  exported as `nowcast_lead1_csi_permille` /
  `nowcast_lead1_persistence_csi_permille`. A persistent gap collapse in
  prod = motion or data regression; check before blaming the client.
  At 5 min and 10 dBZ persistence already scores ~0.8, so this is a
  heartbeat; the fixed leads below are the diagnostic.

### Skill at fixed leads (`lead_skill.rs`, #648)

- `SkillRing` holds ONE forecast in flight per lead (`SKILL_LEADS_MIN` =
  +30, +60), independent of `max_generations`: the lead frame, the analysis
  it was issued from (persistence for the same valid time, an `Arc` shared
  by the slots one generation fills) and its `GridGeom`. Frames stay
  `FrameData` (1 B/px raw), cloned once at issue; ≤ 4 frames, 3 when both
  leads were issued together. Every generation's +60 would be 12 frames at
  a 5-min cadence — the one-in-flight design is why a lead is scored once
  per lead time (+60 hourly), not every generation.
- `poll_once` → `score_leads` after the lead-1 scoring, on the poll
  runtime: an analysis at EXACTLY a slot's valid time scores it; a passed
  valid time drops it (`no_analysis`); a different grid drops it at once
  (`grid_mismatch`, it can never verify). Then empty slots refill from
  the new generation. A lead no frame lands on (horizon < lead, or a step
  that does not divide it) warns once and is never scored.
- `skill::score_with_reference` scores nowcast and persistence over ONE
  mask — pixels all three frames cover. The advected frame is nodata in
  the inflow strip, wider at +60; separate masks compare two samples.
  Lead 1 keeps its separate-mask `skill::score` (numbers unchanged).
- Pixel CSI at `SKILL_THRESHOLDS` = 20 and 35 dBZ (source units, like
  `min_echo`). Gauges carry the LATEST pair; a pair with an undefined CSI
  on either side clears both (absent series) instead of holding a stale
  score — at 35 dBZ a dry week would otherwise serve the last storm.
- `/metrics`: `nowcast_lead_csi_permille` / `nowcast_lead_persistence_csi_permille`
  `{lead="30|60", threshold="20|35"}`, `nowcast_lead_scored_pairs_total{lead}`,
  `nowcast_lead_skipped_pairs_total{lead, reason="no_analysis|grid_mismatch"}`
  (reload-rebaseline deltas, series from boot), Grafana Engines → Nowcast →
  "Skill at fixed leads". Leads and thresholds are constants: each lead
  costs two frames and four series per collection.
- **Object CSI is NOT wired** (follow-up): the tracker segments only the
  analysis (`Generation.cells`), never a forecast frame, and production
  segmentation (`segment_cells_physical`, 2.5 km², `PixelScale::lonlat`)
  differs from the harness's (`segment_cells`, 5 px, uniform scale, 20 km
  gate). Wiring it means segmenting the held forecast frames and choosing
  which segmentation and gate are canonical.

### Estimator parity (#640)

`motion_pipeline::estimate_production_motion` is shared by `generate` and
`skill_spike`: physical radius/coarsening, multi-pair averaging, interval
rescaling and temporal EMA live there. Keep future estimator changes in this
helper. `working_grid_size` is shared too; the harness reads config defaults
for `max_pixels`, `history_frames`, and `min_echo`.

The harness prints baseline/production/persistence pixel and object scores on
the same observations. `--block` and `--search` configure ONLY the historical
single-pair baseline; production uses its own shared policy. The exit-code gate
uses production lead-1 pixel CSI. Object scores are a separate review gate,
not silently folded into the exit code. Each arm starts cold at the second
fixture frame, advances chronologically and never estimates from future
frames. Irregular forecast leads use elapsed timestamps, not frame counts.

The common working grid now follows the production pixel budget (default 4M,
previous harness 6M and a different halving rule), so historical published
scores are not directly comparable. `--max-pixels`/`--history-frames` should
match the collection being evaluated; `--max-lead` caps observation-step leads
for bounded runs. Optional `--growth-decay` retains the historical experimental
tracker arm; this establishes estimator parity, not parity of track bootstrap,
coasting, joins, or raw-byte forecast encoding. See
`docs/nowcast-estimator-parity.md` for measured results and limitations.

## Cell intelligence (V2.2, #544)

- `cells2d` tracks the analysis frame's 35 dBZ cells across generations
  (anisotropic km matching): TRT-lite severity (max dBZ 45/50/55 steps +
  area ≥ 50 km² — deliberately NOT VoxelGrid attributes while voxels are
  beta/unverified), velocity EMA, and the deviant-mover flag = sustained
  ≥5 m/s residual between the track and the ambient motion field (the
  estimator-disagreement right-mover detector). Served as Point features
  via `FeatureEngine` when the collection lists `features` in `apis`.
- **Cell-snapshot HISTORY (#548):** one snapshot per generation is
  retained, `CELL_HISTORY_SNAPSHOTS = 48` deep (~4 h at 5-min cadence,
  ~100 B/track). `?datetime=` on the items endpoint selects the NEWEST
  snapshot inside the interval — animating clients query the exact cell
  situation per rendered frame. No `datetime` ⇒ latest snapshot; instants
  before the retained range (or in the future — cells are analysis-only,
  never forecast) ⇒ 0 features. The collection's temporal extent
  advertises the retained span; by-id GET serves the latest snapshot's
  version of a track. For the MCP track walk (#646), `available_times`
  lists every retained snapshot's instant, quiet ones included, and
  `get_feature_at` serves one track from the snapshot a `datetime` selects.
  It shares `select_snapshot` with `get_features`, so the two cannot pick
  different frames.
- **Lightning join (#549, part 2):** `[collections.nowcast]
  lightning_source = "<id>"` names an events-shape engine-postgis
  collection in the same config (wired second-pass via the
  `ds_core::events::EventSource` trait — engine-nowcast never depends on
  engine-postgis; a missing/non-events id FAILS the collection at load).
  Each generation makes ONE bounded window fetch `(prev anchor, anchor]`
  on the poll runtime (the postgis sync bridge is legal there and only
  there), bins strikes onto cells via the label map (unlabeled strikes
  fall back to the nearest centroid within `LIGHTNING_JOIN_RADIUS_KM`),
  and updates per-track flash stats + the Schultz-style 2σ jump flag
  (`MIN_JUMP_RATE_PER_MIN` floor — revisit against Nordic storm data if
  jumps never fire). Feature properties `flash_count` /
  `flash_rate_per_min` / `lightning_jump` exist ONLY when a source is
  wired; null means unavailable (unknown/outside coverage, source error or
  truncated window). `lightning_coverage` is independently null/false/true.
  A measured zero requires the source to cover the entire labeled footprint
  AND centroid fallback radius. Configure the events source's
  `observations.coverage_bbox` as a guaranteed detection footprint; the
  advertised `extent_bbox` is NOT coverage. Missing coverage config fails
  closed. Coverage gaps clear the jump baseline, never append fake zeros.

## Motion field as a data product (#661)

- `EdrEngine` is implemented for ONE product: the per-generation motion
  field, served by the `area` query as a CoverageJSON `Grid` (`[t, y, x]`,
  one `t` = the generation anchor) with `motion_u` / `motion_v` (east/north
  **m/s**) and `motion_quality` (1 block-matched, 0 filled) at the block
  centres inside the query bbox. `motion_grid` is the pure conversion
  (px/interval on the working grid → m/s; the row axis points SOUTH, so
  `v` flips sign) — keep it I/O-free and unit-test any change against the
  great-circle check there. Location/position queries are rejected;
  reflectivity via EDR is still #523.
- **It is precipitation motion, not wind.** Labels and observedProperty
  ids say `precipitation_motion_*`; a client that renders it as wind is
  misrepresenting steering-level echo motion as surface wind.
- Generations are instances (`get_instances` = the same `reference_times`
  WMS advertises), but an instance's `valid_times` is `[anchor]` — the
  product has one valid time, NOT the forecast leads the WMS layer renders.
  Selection: an instance pin resolves exactly or to the minute (the EDR id
  is the exact RFC 3339 anchor, but the compact id served before #947 was
  minute-precision; `ReferenceTimeNotFound` otherwise) and a `datetime`
  excluding the anchor has no data; with no pin, `datetime` picks the
  NEWEST generation anchored INSIDE the interval (the #548 cell-history
  rule, start bound included); neither ⇒ latest. A window without an
  anchor, pinned or not, and a polygon off the motion grid are
  `LocationNotFound` (404): a `datetime` list skips that instant, where a
  400 failed the whole list (#968, #1500). A generation whose field has no
  blocks or no positive interval (`NoMotionGrid::Degenerate`) is an
  internal error, never that 404. `Generation.interval_secs` is what turns
  the vectors into m/s — it is the SOURCE interval the field was measured
  over, not the nowcast `step`. The #524 EMA now rescales the previous
  field by the interval ratio before blending, so a skipped composite no
  longer biases the blended (and served) speed.
- Block selection is by footprint overlap padded by one block each side
  (a sub-block bbox still gets its block — GRIB's enclosing-cell rule).
  EDR returns nothing outside the area (#966): a rectangle keeps the
  blocks whose footprint meets it, so the overlapping blocks a particle
  client samples up to the edge keep their values and only the padding
  is null; any other polygon keeps the blocks centred inside it (#671).
  A trailing partial block's centre is clamped into the grid so served
  coordinates never leave the spatial extent, and `y` ascends south→north
  like GRIB (ODIM/GeoTIFF are north-first; a client must read
  `axes.y.values` either way).
- **`/preview` coupling:** `server/src/preview.rs` prefers the MAP time
  axis over EDR instants when both exist — because this collection's two
  surfaces are different products (anchors vs leads). Do not make
  `get_available_times` return the leads to "fix" a slider.
- The whole-domain document is ~3k vectors (~30 KB before gzip) — no
  tiling; a client uploads it as one texture and bilinear-samples it, which
  reproduces the engine's own `MotionField::sample` field.
- **Cells as EDR items (#970).** EDR `items` serves the tracked cells
  (the `FeatureEngine`), and EDR GeoJSON requires each to name a query.
  `item_radius` answers it from the served feature's own properties: a
  radius query centred on the cell, `within` = `area_km2` as a disc,
  `datetime` = `observed`. No floor: a circle narrower than a block still
  gets the nearest block through the #671 mask fallback. Renaming
  `area_km2` or `observed` silently drops a cell back to the collection
  URL; `tests/integration.rs` `a_cell_item_names_a_radius_query_that_answers`
  pins it.

## Lightning metrics (#616)

- **`jump_sigma` replaces a bare boolean as the scoring input.** The 2σ test
  already computed the magnitude and discarded it; a 5σ surge and a 2.1σ
  nudge both set `lightning_jump` but are not the same fact. The bool stays,
  now DERIVED from the magnitude so the two cannot disagree.
- `jump_sigma` is `None` until there are ≥2 generations of history — **not
  0.0**, which would claim "measured, no anomaly". A jump with no baseline
  still scores (it happened; it just can't be graded).
- A perfectly flat history has zero spread, making the true sigma infinite.
  Clamped to `JUMP_SIGMA_FLAT_HISTORY` so it stays a renderable number.
- `flash_density_per_km2` normalizes for cell size. A degenerate zero-area
  cell serves `null` — neither `inf` nor `0.0`, which would claim a
  measured-quiet cell (#650). `flash_rate_per_min` is `null` when unmeasured
  for the same reason, and its scoring term then drops out; the tracker sets
  count and rate together, so both are guards, not states seen live.
- `first_flash` is the track's FIRST ever, carried across generations, never
  overwritten by a later one — electrification age, not "most recent".
- Scoring ramps the jump between `JUMP_SIGMA_FLOOR` (2.0, the test
  threshold) and `JUMP_SIGMA_CEILING` (6.0); beyond that the difference
  shouldn't decide a ranking.
### IC/CG split and polarity (part 2)

- `EventPoint.attrs` (`ds_core::events::EventAttrs`) carries the per-event
  scalars. **Flat and `Copy`** — up to `MAX_JOIN_STRIKES` (200k) events cross
  this seam per generation, so a map or `Vec` per event would allocate 200k
  times per cycle on the poll runtime.
- The columns are **opt-in per source**: `[postgis.events]`
  `cloud_indicator_col` / `peak_current_col`. A network that doesn't report
  them declares nothing and nothing is selected. Do NOT add a column here
  without a consumer — `multiplicity_col` was wired end-to-end in the first
  draft of #618 and read by nothing, paying SQL and decode cost per strike
  for a config knob that silently did nothing.
- **A cell with NO strikes reports a zero split, not an unknown one.** The
  split of zero flashes is zero flashes, whether or not the network could have
  classified them. Gating on `saw_split` alone shipped `flash_count: 0` beside
  `cg_count: null` — claiming ignorance about a total the same response
  asserted was zero. `positive_cg_fraction` is the exception and stays null:
  0 of 0 CG flashes has no share. (Coverage is separate: outside the network's
  range `flash_count` should itself be null — #621 — and these follow it.)
- **A three-way distinction, not two.** `cg_count`/`ic_count`/
  `positive_cg_fraction` are absent when no source is wired, `null` when the
  source reports no discriminator, and a number when measured. "This network
  doesn't say" and "no CG flashes" are different facts and only one of them
  licenses a statement.
- **Presence flags must be exactly as fine-grained as the fact they gate.**
  `Tallies` carries `saw_split` and `saw_polarity` PER TRACK. Review on #618
  found the same mistake twice at two granularities:
  - One flag for both facts made a split-only network report
    `positive_cg_fraction: 0.0` for every CG-producing cell — "we checked and
    found no positive flashes" about a question it never asked.
  - A generation-global flag let a cell whose OWN strikes were all
    unclassified report `Some(0)` because some OTHER cell's strikes were
    classified. Degraded detections cluster by cell, so this is not exotic.
- **`positive_cg_fraction`'s denominator is `cg_polarity_known`, not
  `cg_count`.** Peak-current estimation fails on weak signals, so a network
  can classify only part of its CG population; dividing 4 positives by all 10
  CG flashes reports 0.4 where the measured share is 0.8. The denominator is
  served as its own property so the sample size behind the share is visible —
  "3 of 4" and "300 of 400" are the same fraction and not the same evidence.
- **`positive_cg_fraction` is `None` when `cg_count == 0`**, never 0.0 — 0/0
  is not 0%. A cell with only IC flashes has no CG polarity to report.
- Polarity comes from the SIGN of `peak_current`, not its magnitude. A zero
  current yields `None` (no polarity) rather than "positive".
- `positive_cg` is weighted at 0.6 and ramps `POSITIVE_CG_FLOOR` 0.05 →
  `POSITIVE_CG_CEILING` 0.5: a few +CG flashes are normal background, and a
  CG population half positive is already the severe signature, so the term
  saturates there rather than reserving its top half for shares that
  essentially never occur. Test the RAMP, not just the ordering — a relative
  `assert!(a > b)` passes with no ramp at all, which is how the missing one
  reached review.
- **`positive_cg`'s weight follows `cg_polarity_known` (#634).** One flash
  that happened to be positive used to score as 300 of 300. The term is
  absent at `POSITIVE_CG_EVIDENCE_FLOOR` (2) classified CG flashes or fewer,
  and its weight grows linearly to the full 0.6 at
  `POSITIVE_CG_EVIDENCE_FULL` (10), through `Term::with_evidence`. Scale the
  weight, never the value: a scaled-down value is a low share and would
  demote the cell. Absent is right here, not present at 0: one classified
  flash then scores like none, whichever its polarity. The two counts come
  from binomial sampling error, not from labelled storms. The served
  `positive_cg_fraction` stays the raw share, 1.0 for 1 of 1.

## The clutter detector has two sides, and they are measured separately

- **Recall** — `tests/fixtures/clutter-eval-2026-08-24T2025Z.json`, an
  operator-labelled all-negative frame. Baseline 2 of 11.
- **Precision** — `tests/fixtures/clutter-precision-2026-09-04T1245Z.json`,
  a 274-cell widespread-rain frame. Labels are INFERRED, so only assert what
  net displacement alone establishes.
- **Neither fixture alone is a gate.** The all-negative one scores an
  always-true detector at 100%; the rain frame scores an always-false one at
  100%. Any change to `is_likely_clutter` must move one without wrecking the
  other, which is the only reason both files exist.
- **Speed cannot tell slow from stationary**, and on widespread slow-moving
  precipitation that is the entire question. Measured 2026-09-04: 19 of 21
  flagged cells had travelled more than 3 km net, up to 18.2 km, with
  `clutter` LEADING their `significance_reasons` — severe cells demoted from a
  median rank of 20 to ranks 135–197. `CLUTTER_MAX_NET_DISPLACEMENT_KM` vetoes
  that: having gone somewhere disqualifies, whatever the speed.
- **An unknown displacement is not a veto.** `None` falls back to the speed
  and age test, or every snapshot predating #631 would escape the detector.

## Path straightness, and why `track_age` is not evidence (#629)

Observed 2026-08-24: one track id ping-ponging between two fixed echoes 6.3 km
apart reported `track_age: 12`. An hour-long track reads as "definitely real";
this one was two stationary ground echoes and an association failure.

- **`track_age` can be manufactured. Displacement cannot.**
  `net_displacement_km` is measured from `first_centroid` every frame, so an
  association jump cannot inflate it — the jump moves the cell back and forth
  around the same origin.
- **`path_straightness` = net / path-integrated.** Real advection sits near 1;
  the reported track scored ~0.2. The metric works because an association
  failure inflates the PATH without inflating the NET, and nothing else in the
  payload exposes that asymmetry.
- **The two fields answer different questions and both are needed.** A
  *wandering* track has a long path and a short net, so straightness catches
  it. A *perfectly stationary* echo has both near zero, so the ratio is 0/0 and
  straightness is `None` — `net_displacement_km` is what speaks there. Do not
  collapse them into one field.
- **`deviant_mover` is gated on coherence** (`DEVIANT_MIN_STRAIGHTNESS`).
  A track whose own displacement is incoherent has motion estimates that
  measure association noise, and the reported track's spurious
  `deviant_mover: true` reached `significance_reasons` and inflated its rank.
  Unknown straightness does NOT qualify: this awards a bonus, and an
  unverifiable claim should not earn one.
- **It is `null` over flow no block match supports** (`MotionField::matched_at`,
  #651): a block with too little echo to match holds a vector grown from blocks
  elsewhere. Never gate on `measured` instead: the outlier gate rejects a
  counter-flow cell's own match, and the neighbours' flow filled in there is
  exactly what the detector compares with, so that gate silences it
  (`tracks_carry_id_age_velocity_and_flag_deviant_movers`).
- Path length uses `PixelScale::distance`, the same anisotropy-aware helper
  the matcher uses for its gates. A second hand-rolled copy is how the
  Critical Rule 4 drift happened.

## Association cost: distance plus similarity (#639)

Observed 2026-09-07, still live after #629/#637: one track id hopping between
three fixed wind-farm echoes at Kristiinankaupunki, with 11–12 m/s speeds on
the jump frames, a spurious `deviant_mover`, rank 1 "severe" at 54 dBZ with no
lightning, and `likely_clutter` flapping on alternate frames.

- **Pure centroid distance is degenerate for symmetric geometry.** Two
  stationary echoes `d` apart along a uniform flow `f ≥ d` cost the same
  crossed (`(f−d) + (f+d)`) as straight (`2f`). Both predictions sit inside
  the pass-1 gate, so no gate is involved and the assignment is a coin toss
  per frame at ordinary wind speeds. (A swap WITHOUT the tie needs flow above
  the pass-1 gate, > 20 m/s at 5-min cadence, after which pass 2 rematches the
  leftover at raw position and the ids alternate.)
- `objects::MatchCost` adds TITAN-style size and intensity penalties to the
  cost (`AREA_MISMATCH_KM_PER_EFOLD` 2 km, `DBZ_MISMATCH_KM_PER_DB` 0.15 km).
  Both are below `BASE_GATE_KM`, and the gate stays on distance only, so a
  lone evolving cell always keeps its successor; similarity only decides
  between competitors. Both tracker passes use it; the verification harness
  keeps `match_cells` = distance only (Ritvanen centroid matching) so
  object-CSI numbers stay comparable.
- **Every clutter gate is downstream of association.** The swap kicks the
  EMA speed above `CLUTTER_MAX_SPEED_MS` and manufactures 10–17 km of net
  displacement, so `CLUTTER_MAX_NET_DISPLACEMENT_KM` reads a fixed target as
  "travelled". Do not tune the clutter thresholds against a swapping track;
  fix the association.
- **Aged tracks predict with their own EMA velocity; only newborns borrow
  the ambient field.** Displacing every track by the flow is what created
  the tie for stationary echoes in the first place; a stationary track that
  predicts onto itself has no tie to break, so even IDENTICAL fixed echoes
  settle after at most one frame-2 swap
  (`identical_fixed_echoes_settle_instead_of_ping_ponging`). The counter-flow
  rescue in pass 2 is still needed for newborns.
- Still open in #639: the padding constant makes the optimiser maximise the
  NUMBER of in-gate matches before cost, so a gate-edge pairing beats a birth
  plus a death. Pricing "unmatched" is the follow-up — and note the naive
  version (unmatched cost ≈ gate) is a no-op, since a match at `d` beats two
  unmatched entries iff `d < 2c`.
- **Association is observable (#643):** `advance_tracks_with_stats` returns
  births / deaths / pass-1 / pass-2 matches / velocity clamps per generation,
  exported as `nowcast_cell_{births,deaths,pass1_matches,pass2_matches,velocity_clamps}_total`
  (same reload-rebaseline delta scrape as `nowcast_generations_total`) with a
  Grafana panel. A rising pass-2 share is the first sign of swaps; births and
  deaths above real cell turnover mean dropouts (#649). Check these before
  claiming a tracker change helped.
- Test association by WALKING frames with two echoes
  (`fixed_echoes_of_different_size_keep_their_ids_in_flow`); the straightness
  test sets `path_length`/`net` by hand and pins the symptom, not the cause.

## Severity and trend hysteresis (#623)

Both fields flapped on coherent tracks. Reported 2026-08-24: one clean
50-minute track, growing monotonically the whole time, changed `severity` nine
times and alternated `volume_trend` six times. A client animates that as a
storm exploding and collapsing every five minutes.

- **Cause was hard binning, not bad data.** `max_dbz` noise runs about +/-2 dB
  and the bins are steps at 45/50/55, so a cell parked near a boundary crosses
  it every frame without changing physically. `volume_trend` was a bare
  `volume >= prev.volume`, which forces an answer even when nothing moved and
  lets noise pick it.
- **Severity hysteresis is ASYMMETRIC and that is the point.** Rising is
  immediate; falling must clear `SEVERITY_DOWNGRADE_DEADBAND_DBZ` below the
  step. Under-calling a strengthening storm while a filter waits for
  confirmation is the one failure mode worth avoiding, so the damping only
  ever applies downward. A genuine collapse still drops in a single frame,
  because the relaxed test is re-evaluated rather than a dwell counter.
- **Cost: severity is now path-dependent.** Two cells with identical current
  pixels can report different severity if they arrived from different
  directions. Inherent to hysteresis, and the intended trade against a value
  that changes for reasons unrelated to the weather. `severity()` stays
  memoryless for cells with no history; `severity_hysteretic()` is for tracked
  ones.
- **`volume_trend` holds its previous verdict inside `TREND_FLIP_DEADBAND`,
  measured from an ANCHOR — not from the previous frame.** The anchor is the
  volume at which the current verdict was last confirmed, carried on the track
  as `trend_anchor_volume` and reset only when the verdict is confirmed.
  - Holding, not recomputing, is what stops the alternation.
  - Anchoring is what stops the hold from becoming a trap. Measuring against
    the previous frame meant a real trend whose per-frame change never cleared
    the band could never flip the verdict — 5% growth per frame for twenty
    frames is a 165% increase that would still have reported "decaying".
    Caught in review on #627. Genuine noise oscillates around the anchor and
    never accumulates; a real trend accrues until it clears the band.
  - `TREND_MIN_VOLUME_CHANGE` is an absolute floor alongside the relative one.
    A marginal cell has volume near zero, so 10% of it is also near zero and
    any wobble flips the verdict. **Uncalibrated** — picked from the units,
    not from measured marginal-cell traces.
  - With no previous verdict AND a change too small to call, it stays `None` —
    unknown beats a coin flip presented as a measurement.
  - Test trend behaviour by WALKING a series, not with single steps. The
    single-step tests in the first draft passed while the trap was present.
- Severity feeds significance at weight 1.0, so stabilising it stabilises the
  ranking too. Tests pin that the raw binner flaps 7 times on a sequence where
  the hysteretic one flaps 0 — without that precondition assertion the fix
  could be passing for the wrong reason.

## The null contract, and why the scorer does not follow it

Reported by a model consuming the live `/mcp` surface on 2026-08-24 (#620-#623;
see `docs/cell-intelligence-plan-amendment.md`).

- **A flag that cannot be computed is `null`, not `false`.** `deviant_mover`
  is null until the track has a velocity and where the flow is only filled; `lightning_jump` is null until two
  prior generations give the 2sigma test a baseline. `false` claims the test ran
  and cleared the cell.
- **`significance_reasons` must not name a term that contributed nothing.**
  Every weighted term lands in `contributions`, including flags that are false
  or unknown, so an unfiltered top-3 cited `deviant_mover` as a reason on a
  cell whose motion was unknown. Negative contributions stay: "demoted as
  likely clutter" is a real reason a cell ranked where it did.
- **Flags are BONUS terms, outside the denominator, bounded by construction
  (#645).** The GRADED terms — severity, max_dbz, area, flash_rate,
  positive_cg, vil, echo_top, beam_coverage, impact — form a weighted mean.
  A positive bonus (`deviant_mover`, `lightning_jump`, `intensifying`) fills
  the remaining headroom, `s += (1 − s)·w·v/D`, composing as a soft OR so
  three signals at once cannot push the top cells past 1.0 into a clamped
  tie ordered by id. A negative bonus weight is a multiplicative DISCOUNT,
  `s *= 1 − |w|·v`, with `|w|` the fraction removed at full value: `clutter`
  is −0.9 (keeps a tenth), `weakening` −0.15. Discounts are NOT relative to
  the graded mass — an additive −1.5 over a mass of 3.4 removed 0.44 and
  left the live Utajärvi clutter cell (60 dBZ under a 650 m beam) at rank 1.
  `contributions` still sum to `raw`. Two things follow. A flag that did not
  fire dilutes nothing: the old all-in-denominator mean capped a plain cell
  at 0.51 and packed the weak class into a tenth of the range (#636). And an
  UNKNOWN flag scored as 0 is identical to an absent one by construction, so
  the old trap — dropping an unknown flag shrank the denominator and
  promoted every newborn, i.e. every re-detected fixed echo — cannot
  re-open. The payload still says `null` for what it does not know. Pinned
  by `unknown_motion_scores_as_no_bonus_not_as_an_absent_term`,
  `flags_that_did_not_fire_do_not_dilute_the_graded_mean`,
  `bonuses_cannot_push_the_score_past_one` and
  `a_discount_removes_its_fraction_whatever_else_is_wired`.
- **Trend is two bonuses, `intensifying` (+0.5) and `weakening` (−0.15, a
  discount), ramped 0..0.4 dBZ/min** — the tracker's own clamp, which
  `MAX_CELL_TENDENCY_PER_S` now derives from
  `ds_core::cell_facts::INTENSITY_TREND_CEILING_DBZ_MIN` so the two cannot
  drift. Only the side that fires is emitted; a steady cell emits neither.
  The old single `trend` term ramped ±2 dBZ/min around a 0.5 centre, so every
  aged cell sat in 0.4..0.6 and a steady cell carried a constant half-credit
  cited as a reason on 145 of 274 cells of a widespread-rain frame. `trend`
  is no longer a weight name: a `[nowcast.significance] trend = …` line
  fails the collection at load, as any unknown name does — and so does
  zeroing severity, max_dbz and area together (nothing graded left).
- **`significance_reasons` names demotions too.** `clutter` and `weakening`
  in the list are reasons a cell ranked LOWER (the MCP tool text says so);
  `significance_is_demoted()` is true whenever any discount fired, weakening
  included. `significance_contributions` (#650) carries the signed values —
  see the fact-sheet section.
- **One absent/null rule for every optional join group (#650).** Lightning,
  impact and radar: ABSENT when no source is wired; present with its
  per-generation keys `null` when the source is wired but this generation's
  join was skipped (source error, no radar sites yet, bad grid bbox); values
  when the join ran, where `null` inside the group means "nothing there" or
  "not computable". `lightning_coverage` is the one key that keeps its value
  on a failed fetch: it describes the source's configured footprint. Presence is keyed on the engine's `*_configured` flags passed
  to `cell_feature`, never on whether the fact sheet holds the group — keying
  on the fact sheet is how a skipped impact join used to drop its keys while
  a skipped lightning join nulled them.

## Fact sheets + significance ranking

- **`ds_core::cell_facts::CellFactSheet` is the one description of a cell.**
  `score_cells()` builds it ONCE per generation from `CellTrack` + grid
  geometry and stores it (with its score) in `CellSnapshot.cells` as
  `ScoredCell`. Four consumers read it — served feature properties, the
  ranking, any future narrative, and the #541 V2.4 learned-model feature row
  — so all four see identical numbers by construction. Do NOT reconstruct
  cell attributes at request time; that is how two of them drift.
- Rounding to meaningful precision happens in `score_cells`, not in
  `cell_feature`: 5 lon/lat decimals ≈ 1 m, much finer than the
  source-dependent, pixel-budget-coarsened working grid,
  and raw f64s roughly double the GeoJSON payload to carry noise.
- **Ranking is `ds_core::significance`** (domain-agnostic: it sees normalized
  `Term`s, never a storm cell). Weights come from
  `cell_facts::DEFAULT_CELL_WEIGHTS`, overridable per collection via
  `[nowcast.significance]`; an unknown term name FAILS the collection at
  load rather than silently keeping a default nobody chose.
- **Ranked on the rounded score** (#644): `score_cells` calls
  `rank_quantized(.., SIGNIFICANCE_DECIMALS)`, so the 4-dp number a client
  sorts on is the number the rank came from. Ranking raw and serving rounded
  let two cells 3e-5 apart get distinct ranks in raw order but tie on the
  wire, where the id-string tie-break can point the other way — a limited
  page then held rank 2 without rank 1 (the #635 hole, second form).
- Served as `significance` (0..=1), `significance_rank` (1-based within the
  snapshot), `significance_contributions` and `significance_reasons`. The
  explanation is load-bearing: a weight table with no ground truth has to be
  arguable to be tunable.
- **`significance_contributions` is the signed breakdown (#650):** a list of
  `{term, value}` records (`PropertyValue::Object`), biggest magnitude first,
  every term that moved the score — negative for a discount (`clutter`,
  `weakening`). Values are rounded to `SIGNIFICANCE_DECIMALS` like the score
  and sum to it up to rounding (to the unclamped `raw`, which differs only
  under a negative graded weight override). A term that rounds to zero is
  neither served nor a reason, so `significance_reasons` is always the first
  three terms of this list. It is the one served property NOT in
  `filterables`: a record has no exact-match form, and accepting it would
  answer every filter with zero cells instead of a 400.
- `impact_exposure` serves `ImpactFacts.exposure` — the input to the heaviest
  default term — rounded in `cell_feature`, not `score_cells`, because it is a
  scoring input and the ranking must keep seeing the unrounded value.
- `age_minutes` sits next to `track_age`: wall-clock minutes since first
  detection (0 for a newborn), accumulated on the track as `tracked_secs` from
  each match's own span. A coasted or skipped frame therefore counts at its
  real length, where `track_age` counts only observations.
- **Absent GRADED terms renormalize.** A cell with no volume/impact/lightning
  data simply omits those terms. That is why wiring a new source later needs no
  config flag day — but it also means `measured-quiet` ranks BELOW
  `unknown`, which is correct (measured zero is information) and worth
  remembering when a newly wired source appears to demote everything.
- Term normalization ceilings live in `cell_facts` (`DBZ_CEILING` 60,
  `VIL_CEILING_KG_M2` 50, …). Volume-derived terms are scaled by
  `beam_coverage`, so a far-range cell cannot ride an inflated VIL to the
  top of the list.
- **Sortable via `?sortby=`** (#605). Base set: `significance`,
  `significance_rank`, `max_dbz`, `area_km2`, `track_age`, `speed_ms`,
  `bearing_deg`, `intensity_trend_dbz_min`. `flash_count` /
  `flash_rate_per_min` are added only with `lightning_source` wired, and
  `impact_boundary_eta_minutes` and `impact_eta_minutes` only with
  `impact_source` — **`sortables()` is
  instance-dependent**. A property absent from every feature sorts to a
  no-op (`sort_features` sees it missing everywhere and falls through to
  the id tie-break), so advertising an unwired one would answer 200 in id
  order — the silently-ignored-parameter failure the whole surface exists
  to remove. Resolved once by `recompute_sortables()` whenever a source is
  wired and stored on the engine, so the accessor is a borrow and there is
  one list to maintain rather than one per source combination.
## Clutter mitigation (#614)

- A **persistent, near-stationary** echo is flagged `likely_clutter` and
  demoted by a negative `clutter` term. Reported from production: wind
  turbine clutter near Oulu ranked #1 on a quiet day, because every
  significance term measures intensity, size, trend or impact and **none
  asks whether the echo is meteorological**. Clutter is bright, compact,
  persistent and usually over a town, so it scores well on nearly
  everything.
- Thresholds in `ds_core::cell_facts`: speed < `CLUTTER_MAX_SPEED_MS` (3.0,
  matching `DEVIANT_MIN_CELL_SPEED_MS`) **and** age ≥ `CLUTTER_MIN_AGE` (6
  frames ≈ 30 min). Both conditions matter — a real cell can crawl briefly
  in weak flow, but one holding position *and* high reflectivity for half an
  hour is a fixed object.
- **A newborn track is never flagged.** `speed_ms` is `None` until the
  second observation; reading that as "stationary" would flag every cell for
  the first frames after a reload.
- **Demoted, never dropped.** The flag is a served property, so a client can
  say "persistent stationary echo, probably a wind farm" instead of either
  "severe storm" or nothing. Excluding would let a false positive delete
  real weather with no trace — the opposite of the absent/null/value
  discipline everywhere else here.
- **Mitigation, not detection.** Wind turbine clutter is a hard upstream QC
  problem; this only stops a fixed echo dominating a ranking. A known-site
  clutter mask (option B in #614) is the precise complement and is not
  built.

- `severity` is deliberately NOT sortable — as a string it orders
  `moderate < severe < very_severe < weak`, which looks almost right and
  buries the weakest cells at the end; use `significance`, which already
  incorporates it.
- Sorting happens in `get_features` **before** the offset/limit slice, via
  `ds_core::feature::sort_features`. Do not reorder those two steps.
- NOT yet wired: a `min_significance` filter, and the `volume` /
  `environment` fact groups.

## Beam geometry (`radar.rs`, #642)

- `[nowcast] radar_source = "<id>"` names an `odim-volume` collection in the
  same config (its NETWORK engine, e.g. `radar-fi-volume-s3-h5`). Wired
  second-pass via `ds_core::radar_sites::RadarSiteSource`, exactly like the
  lightning join; a missing or non-volume id FAILS the collection at load.
- **Data-only.** `radar_sites()` is one catalog snapshot per generation — no
  volume decoding, no S3. That is what makes this shippable before the full
  3-D cell join (#642 step 2, blocked on #293).
- Per cell: `nearest_radar_id` / `nearest_radar_name` /
  `nearest_radar_distance_km` (nearest by great-circle distance, whether or
  not it covers the cell), `in_radar_coverage` (null when the site advertised
  no range — "cannot say" is not "not covered"), and — only within the
  LOWEST sweep's own range, which can be shorter than the coverage radius —
  `beam_height_m` (lowest sweep's centre, metres above MEAN SEA LEVEL:
  antenna height + 4/3-Earth rise; there is no terrain model) and
  `beam_elevation_deg`. Tri-state like the other groups: absent when no
  source is wired, all null when the source advertised no sites yet.
- The "no sites" warning fires once per empty stretch, not per generation
  (`radar_empty_warned`), and an info line marks the resume.
- Why it exists: a bright stationary echo under a beam a few hundred metres
  up is a wind farm; the same echo under a beam 3 km up is weather. This is
  the frame-one clutter evidence #620 needs, and the range context every
  radar-derived number needs (Block A of #624). Not a significance term yet.
- The beam math has ONE home: `ds_core::geo::{slant_to_ground_height,
  beam_height_at_ground, FOUR_THIRDS_EARTH_M}`; engine-odim's voxel sampler
  re-exports it. Do not re-derive it here.

## Impact context (`impact.rs`)

- `[nowcast] impact_source = "<id>"` names any polygon **Features**
  collection (municipalities, catchments, service regions). Wired
  second-pass in `admin.rs`; a missing id or one not wired to the Features
  API FAILS the collection at load.
- **Compatible reloads retain the nowcast (#604).** GeoJSON still rebuilds to
  reread its file; a nowcast with unchanged config and the same raster engine
  receives fresh auxiliary sources through one `ArcSwap` snapshot. The
  retained source geometry/default-product contract must match too; the
  engine refuses reuse if that contract changed during retained history.
  `prepare_dependency_update` stages a validated replacement without changing
  live state. The server applies it only after accepting the complete reload.
  One generation uses one snapshot, including lightning, impact and radar;
  old in-flight work completes with its old inputs, and the next generation
  picks up the new ones. Existing forecasts and cell fact sheets remain
  immutable, so a reload at the same source anchor neither advances tracks
  twice nor recomputes historical impacts. No raster I/O occurs while rebinding.
- A replaced lightning source starts a new jump baseline (`lightning_epoch`),
  clearing carried flash history/first-flash time, including coasting tracks,
  while preserving radar track identity. Comparing rates from different
  sources would manufacture jumps. Impact/radar joins have no cross-generation
  statistical baseline. Sortable/filterable capabilities remain those of the
  unchanged nowcast configuration.
- Raster-source replacement, nowcast tuning changes, and incompatible source
  geometry/product contracts still rebuild. Missing or wrong-kind named
  sources still fail load validation, including reuse candidates. To remove a
  join, remove its nowcast setting too. This is a conservative compatibility
  boundary, not an unrestricted registry lookup.
- Unlike `lightning_source` (postgis only, all built in the first pass),
  impact sources are resolved against a **snapshot of `feature_engines`
  taken before the nowcast pass** (`base_feature_engines`). Nowcast engines
  are themselves `FeatureEngine`s and get inserted as that loop runs, so
  resolving against the live map would make `impact_source = "<another
  nowcast>"` succeed or fail purely on config declaration order. Pointing at
  a nowcast collection now fails deterministically, with a message that says
  why.
- `impact_name_property` (default `"name"`) is the display name;
  `impact_weight_property` is an optional numeric property (population,
  households, insured value) that log-weights exposure. Without it, scoring
  is purely geometric — honest, but it cannot rank a city above a village.
- **ONE bounded `get_features` call per generation**, then all
  point-in-polygon locally — never one call per cell (an impact source may be
  a sync bridge over a database; the `EventSource` contract, same reasoning).
  A source error degrades to "no impact context this generation", never a
  failed generation.
- The fetch bbox is the working grid **padded by `pad_for_lookahead`** —
  `MAX_CELL_SPEED_MS × LOOKAHEAD_MIN` (~126 km), longitude widened by
  latitude and capped at 20°. Without the pad, a cell at the composite edge
  moving outward — which is what coastal and border radars produce
  constantly — reports `approaching: null` for a real imminent arrival,
  which is worse than reporting nothing because it looks like an answer.
- A malformed grid bbox **fails the join**, it does not fall back to an
  unfiltered query. Dropping the filter would pull the source's whole
  catalog every generation, silently.
- Arrival is decided on the source feature **id, not the display name**.
  Names are not unique in every plausible source (service areas, postal
  regions), and a name comparison would suppress a genuine transition
  between two same-named polygons.
- Resolution: `over` = the area under the centroid; `approaching` = the
  first *different* area along the motion vector within `LOOKAHEAD_MIN`
  (60 min, sampled every `STEP_MIN` = 2 min — 30 probes per cell, bbox
  prefiltered). A track with no velocity gets `over` only; inventing an ETA
  from no velocity is worse than no ETA.
- **The ETA is the time to the area's edge** (#622), never to the town it is
  named after, which can be an hour further on. `impact_boundary_eta_minutes`
  says so in its name; `impact_eta_minutes` is the same value under its first
  name. Any text naming `impact_approaching` with a time says "edge" or
  "boundary".
- Exposure: `over` ⇒ the area's weight; `approaching` ⇒ weight × linear ETA
  decay × `APPROACHING_FACTOR` (0.7). Weight is log-scaled between
  `WEIGHT_FLOOR` (100) and `WEIGHT_REFERENCE` (700 000 ≈ a capital) —
  **linear population weighting would collapse everything but the capital
  to ~0**, which is why the log ramp is load-bearing rather than cosmetic.
- A feature missing the weight property falls back to weight 1.0, NOT 0.0 —
  treating a missing value as zero would silently erase that area from
  every ranking.
- Feature properties `impact_over` / `impact_approaching` /
  `impact_boundary_eta_minutes` / `impact_eta_minutes` / `impact_exposure`
  exist ONLY when a source is wired, and are all `null` when this generation's join was skipped (the shared
  group rule above). `impact_exposure` is a number whenever the join ran —
  0.0 when nothing is near — so it tells a null `impact_over` meaning "over
  no area" from one meaning "not joined".
- `testdata/municipalities.geojson` carries a `population` property joined
  from Statistics Finland (`vaestoalue:kunta_vaki2025`, 308 municipalities,
  2025 figures) — that's what makes the example config's weighting real.

## Gotchas

- `growth_decay = true` (experimental, default OFF — gate verdict on #546
  says it stays off) adds a SECOND full-grid `sample_u8` per lead (the
  advected label map, in both the U8 and f32 arms) — roughly 2× per-lead
  sampling cost, against the grain of #528's linear-cheap-leads work.
  Budget for it before ever flipping the flag on.
- Advection is Lagrangian persistence: no growth/decay; 35+ dBZ convective
  cores lose skill beyond ~1 h (phase-4 territory). Inflow boundaries
  become nodata — never echo.
- A TIME-less request resolves to `times.last()` = the FURTHEST forecast
  (API-layer convention). Clients should send explicit TIME; /preview does.
- `min_echo` is in the source's physical display units (dBZ for radar
  composites). A unit-converted source (e.g. K) needs it overridden.
- Config: `horizon` (default PT2H), `step` (default source cadence),
  `history_frames` ≥ 2, `poll_interval_secs` (30), `max_generations` (6),
  `max_pixels` (4 M), `min_echo` (10.0), `[nowcast.significance]` weight
  overrides (all optional; unknown names rejected), `impact_source` +
  `impact_name_property` (default `"name"`) + `impact_weight_property`.

## Track continuity (#649)

Observed tracks get first association priority. An unmatched track is retained
for one generation for reassociation only; it never appears in features,
lightning joins, ranking, or growth/decay labels. Rescue uses elapsed time since
the last actual observation, so velocity is not doubled and age increments
only once. Death telemetry is delayed until the coast expires.

At startup, replay at most the last eight retained source frames before the newest
anchor, one frame at a time, using segmentation and association only. Replay
uses the same blocking-fetch ceiling as motion history; replaying the whole
48-snapshot serving history would multiply startup I/O stalls. Replay
publishes no forecast runs and changes no generation/association metrics. It
recovers motion, observed age and hysteresis; sustained deviation from ambient
flow starts afresh because replay does not estimate that field. Historical lightning is not
requeried. Unreadable frames break replay continuity. IDs use an epoch-based
seed instead of restarting at one. Long-term clutter climatology/persistence
and split/merge lineage remain separate work (#620/#551).

## Physical cell scale (#647)

Live segmentation and startup replay use `CELL_MIN_AREA_KM2 = 2.5`, summing
member-pixel areas with each row's latitude. The old 10-pixel floor was about
14 km² on the coarsened FMI grid; source resolution and `max_pixels` determine
working resolution, never a universal 500 m. Small retained cells can therefore
increase in number. Row areas are computed once before segmentation.

Each frame contributes at most `MAX_TRACKED_CELLS` (1024) cells to tracking,
live and in the startup replay alike: association pads a square cost matrix to
the larger of the previous and current counts and solves it in O(n³), so its
cost needs a ceiling. A frame holding more keeps the cells largest by
`CellBlob::volume`, ties in scan order, still in scan order, so frames under
the cap segment exactly as before; the rest are labelled 0 like sub-floor
specks and never tracked, joined, ranked or served. Both paths segment through
`NowcastEngine::segment_tracked_cells`; the first frame over the cap logs a
WARN, later ones debug. The busiest fixture, the OPERA composite on its
1900 × 1100 working grid, segments ~600 cells, about half single pixels;
the Nordic and German composites 51 or fewer, the clutter-precision rain
frame holds 274.

`PixelScale::lonlat` uses row latitude for east-west distances; centroid
matching, velocity, path length, lightning attribution and coverage bounds all
share it. Severity, served area and flash density use the summed footprint area,
not the intensity-weighted centroid's latitude. The motion estimator's global
search/coarsening scale remains a mid-latitude approximation; its EDR output
already converts each vector at its own latitude. Pixel-only verification
segmentation and its uniform matching scale stay unchanged for comparability.
These unit corrections do not recalibrate clutter thresholds or establish
classifier precision on confirmed convective examples.
