# engine-cap crate — Claude Instructions

OASIS Common Alerting Protocol (CAP) v1.2 alert engine (#396). Implements
BOTH `FeatureEngine` (one Feature per alert area) and `MapEngine`
(severity-shaded polygon fill) over one poll-and-swap `Catalog`. It is the
first vector→raster `MapEngine`: it fills alert polygons into the output
pixel grid with `ds_render::rasterize::fill_polygon` (#397) fed by
`ds_core::geo::geometry_to_pixels` — vertices projected via
`OutputCrs::world_to_fraction`, never per pixel. Its ds-render dependency is
an approved exception (root CLAUDE.md, Shared Domain Machinery).

## The load-bearing gotcha: coordinate order

**CAP polygons/circles are `lat,lon` (spec §3.3.4); `ds_core::Geometry` is
`[lon, lat]`. `src/parser.rs` swaps on ingest** — pinned by an
absolute-position test (a Helsinki alert must land at lon≈25, lat≈60).
Rings are closed defensively; `<circle>` → an N-gon (`circle_segments`,
default 64) on the geodesic via `destination_point`, carrying `radius_km`
as a property.

## Source & SSRF guard

- **Exactly one of `data_path`** (local dir of `*.xml`, subfolders
  included; a temporary basename such as an in-progress `.name.xml`, #1009,
  and any file in a hidden folder below `data_path`, such as rsync
  `--delay-updates`' `.~tmp~/`, #1029, are skipped:
  `ds_core::temp_files::is_temporary_below`), **`feed_url`**
  (Atom/RSS index → linked CAP docs) **or `[cap.wis2]`** (WIS2 push, see
  below). The first two go through `ds-storage` from the background poll
  runtime only. The feed fetches the index then the linked
  docs with `DataStore::get_many` (bounded concurrency, per-object timeout,
  origin-grouped). Both sources fetch their documents in chunks of
  `FETCH_CHUNK` (8), each parsed and dropped before the next is fetched:
  `get_many` holds a whole batch's bodies until it returns, so the chunk,
  not the feed's or the directory's length, bounds the bytes held at once
  (`fetch_in_chunks`). Links with a query string go the same way (#1613),
  through `DataStore::get_query_documents`, grouped by origin, at most 64 a
  poll (`MAX_QUERY_ENTRIES`); no chunk of them starts `QUERY_LINKS_BUDGET`
  (120 s) after the first, and the rest count as failed documents. Never
  fetch links one blocking call each. Each source keeps its last successfully parsed copy per
  document URL/path. Failed downloads/parses keep that copy while successful
  documents update normally; a document absent from a successfully read index
  is removed. Partial refreshes publish usable data and return an error, with
  live health degraded until a complete refresh succeeds. An empty valid
  index clears the collection; malformed/truncated/non-feed indexes fail.
  Listing/index failures preserve the catalog but still advance `as_of`,
  TIME metadata and cache time keys, so expiry continues during an outage.
- **Feed SSRF guard:** an entry link is fetched only if it shares the feed's
  EXACT origin (scheme+host+port — not a prefix; `https://feed` rejects
  `https://feed.evil.com`) or matches an explicit `feed_allowlist` URL
  prefix; others are dropped with a WARN. Stops a compromised feed pivoting
  the server to `http://169.254.169.254/…` or internal hosts.
- Generic HTTP feed/index/document fetches through ds-storage reject redirects
  (#431), including same-origin redirects. Configure final URLs directly; a
  redirect is a refresh error and last-good documents follow normal retention.
- **Per-document budget (`parser::check_budget`).** `parse_document`, the
  one parser every source shares, rejects a document (an `Err`, counted
  like any document that does not parse; never truncated) with more than
  10 000 `<area>`s, 10 000 `<polygon>`s and `<circle>`s, 1 000 000 vertices
  (a circle counted as its default 65-vertex ring), an `<identifier>` or
  `<sender>` over 1 KiB (every record id, id index key and property map
  repeats them), or more area-record bytes than it may derive:
  `Catalog::build` copies the alert- and info-level fields into every area,
  so the estimate charges them once per area, against max(8 MiB, 32 × the
  document's parsed size), and each alert of a multi-alert document against
  its own. Areas, shapes and vertices stop the read as soon as one is over.
  So does an element nested deeper than `MAX_DEPTH` (64, #1614), before
  its name joins the path every deeper element is matched by.
  A restored snapshot's alerts pass the same check one by one, so a restart
  keeps whatever the parser accepted. A new field `build_properties` copies
  goes into `per_area_copy_bytes`, a new parsed one into `parsed_bytes`.
- Config (`CapConfig` in ds-core) validated at load: exactly one of
  `data_path` / `feed_url` / `[cap.wis2]`, `feed_url` http(s), non-empty
  `language`, `poll_interval_secs > 0`, positive ISO 8601 `default_ttl` /
  `retention_grace`, `circle_segments >= 3`, `max_alerts > 0`,
  `validate_wis2` for the subscription.

## WIS2 mode (`[cap.wis2]`, `src/wis2.rs`)

Push instead of poll: the engine subscribes to WIS2 Global Broker topics
through `ds-wis2` (read `crates/ds-wis2/CLAUDE.md` first — sessions, the
6×-per-cache duplicate fact, download policy) and accumulates alerts in
memory. Things that differ from the pull sources:

- **Lifecycle.** `new()` builds the accumulator only — no network — and the
  collection boots `Degraded("connecting to WIS2 broker")`. `poll_loop()`
  starts the pipeline (it is the only entry point guaranteed to run on
  `poll_runtime()`; the constructor runs on the request runtime), applies
  every resolved notification, rebuilds the catalog at most every 5 s when
  dirty and at least every `poll_interval_secs` (the forced tick only marks
  a rebuild due; the 5 s ticker performs it). `live_health()`
  reports the session (`/health` overrides the boot status at runtime;
  a disconnect shorter than `degrade_after_secs` is not surfaced — the last
  catalog keeps serving and the session resumes its QoS-1 backlog).
- **The 5 s dirty floor is load-bearing.** Every rebuild sets `as_of =
  now`, and `as_of` is the TIME-less WMS cache key (`resolve_time(None)` ⇒
  `as_of`, the same substitution `get_raster_tile` makes — root `CLAUDE.md`
  step 7); two catalogs must never share one second. Config validation
  keeps `poll_interval_secs >= CAP_WIS2_MIN_POLL_INTERVAL_SECS` (ds-core, 5)
  in WIS2 mode and `WIS2_DIRTY_REBUILD` derives from that constant. The
  forced rebuild keeps expiries evicting when the feed is quiet.
- **The ingest loop is `biased` with the tickers ahead of the message
  arms**, so a QoS-1 backlog replay (channel continuously ready) cannot
  starve rebuilds. `rel=geometry` downloads are overlapped up to
  `WIS2_HINT_INFLIGHT` (8) in a `FuturesOrdered`, so notifications are
  applied in resolver completion order; the upstream payload resolver can
  already have reordered them, so ingestion must still handle deletion
  before document. Beyond that the pipeline channel backs up as before.
- **Accumulator semantics** (`Wis2CapSource`): one entry per CAP
  `(sender, identifier)`, newest `pubtime` wins and records its `current_data_id`;
  `rel=deletion` withdraws an alert only when it names the data_id that
  holds the *current* content and is not older than that content. Deletion
  always records a `data_id` tombstone, including unknown data IDs: the
  upstream concurrent resolver can finish a deletion before its document.
  Known withdrawn messages are also tombstoned by `(sender, identifier,
  sent)` to prevent resurrection through another cache URL. Ordering uses
  publication time. A tombstone is kept until the withdrawn alert's own
  validity end plus `retention_grace` (`Tombstone::valid_until`, #1612):
  the duplicate filter forgets after `dedup_window`, and a copy delivered
  later would bring the alert back while it is valid. A withdrawal that
  arrives first learns the end from the copy it keeps out
  (`extend_tombstones`). Never less than an hour since receipt, or
  `retention_grace` when longer, which is all there is while the end is
  unknown (no copy seen, or no `<expires>` and no `default_ttl`). Both
  tombstone maps are capped at 100,000 entries per rebuild, the oldest
  received leaving first. A genuinely newer reissue can return. Documents with
  several `<alert>`s are indexed per sender/identifier.
  `Update`/`Cancel` references are applied **at ingest** using the exact CAP
  triple and publication ordering; a stale cancellation cannot remove newer
  content. Status filtering happens before any withdrawal or replacement;
  `Cancel`/`Ack`/`Error` are never stored — a non-renderable message has no
  validity of its own and would otherwise sit for the 7-day fallback
  suppressing a re-issued identifier. Eviction once every info's validity
  end (`<expires>`, else onset + `default_ttl`, else receipt + 7 d) is more
  than `retention_grace` (PT1H) in the past. Past `max_alerts` (10 000),
  still-valid alerts are evicted least-important first (#805): onset still
  ahead, then lowest severity, oldest-received only as the tie-break
  (`eviction_rank`). Each is counted in `cap_wis2_evicted_valid_total`,
  logged as a WARN, and the collection is `degraded` while over capacity.
  `received` is refreshed by every in-place revision
  (same-or-newer pubtime), so both anchors follow the source's latest
  affirmation. **`data_id_index` invariant:** exactly the
  `(current_data_id, (sender, identifier))` pairs of the held alerts — an older
  revision arriving late is not indexed, and every removal path
  (deletion, Update/Cancel withdrawal, expiry, `max_alerts`) unindexes
  through `Accumulator::remove_alert`; `assert_index_consistent()` is the
  test oracle. `len()` is an atomic mirror — `/metrics` never takes the
  accumulator lock from a request worker.
- **Every record is bound to its centre-id** (`Notification::centre`, the
  topic's; read `crates/ds-wis2/CLAUDE.md`): a collection may subscribe
  several centres or a `+` centre level, and `data_id`, `pubtime` and the
  CAP `sender`/`identifier`/`sent` are all the producer's own statements.
  `Entry::centre` is the centre whose notification holds the current
  content, and both tombstone maps key on `(centre, key)`
  (`wis2::Scoped`). A deletion withdraws only alerts its own centre
  published under that `data_id`; an alert reusing a held `(sender,
  identifier)` from another centre is ignored, neither replacing nor
  re-homing it (its references still act on its own centre's alerts); an
  Update/Cancel withdraws only alerts held from its own centre; and a
  tombstone blocks only its own centre's later copies. A record without a
  centre (`None`: restored from a snapshot written before centres were
  recorded) belongs to every centre, as it did; a revision records the
  centre. The `data_id_index` stays keyed by `data_id`: the centre check
  is in `delete`. The pipeline drops a `pubtime` more than
  `MAX_PUBTIME_SKEW` (1 h) past receipt, and `apply_with_hint` ignores one
  past its `now` the same way, so no ordering decision here sees it.
  Feed and directory sources have one origin and none of this applies.
- **Supersede/Cancel is NOT WIS2-specific.** `supersede::resolve_references`
  runs in `refresh()` for directory/feed sources after status filtering:
  newest `<sent>` per `(sender, identifier)`, exact `(sender, identifier,
  sent)` references withdrawn, and `Cancel`/`Ack`/`Error` never rendered.
  Timestamps compare as UTC instants. Malformed/incomplete references are
  warned and ignored; they must never act as sender/revision wildcards.
  `references_withdrawn_by` is shared with WIS2 ingestion. WIS2 rebuilds
  do **not** reapply stored Update references: their original publication
  ordering has already been applied, and replaying them would suppress a
  later reissue. References remain present in feature properties.
  Withdrawals are counted once by full message identity for pull sources;
  WIS2 counts actual ingest-time removals.
- **MeteoAlarm geometry.** The hub's CAP XML is geocode-only (NUTS3 /
  EMMA_ID, no `<polygon>`), but each notification — one per alert × info ×
  area × **geocode** (`indexInfo`/`indexArea`/`indexFeature`, 0-based in
  document order) — carries a `rel=geometry` link to that one zone's exact
  polygon. With `geometry_links` (default on) it is downloaded **on
  arrival** — the links are pre-signed and expire about an hour after
  publication, so a late replay cannot recover them — sanity-checked
  against the notification bbox, and attached to that area as one **part**
  of `CapArea.hint_geometry` (`CapAreaHint.parts`, keyed by
  `indexFeature`, else by a polygon fingerprint). An area that is several
  zones — FMI's "Selkämeren pohjoisosa, Perämeren eteläosa, Perämeren
  pohjoisosa" is ONE `<area>` with three EMMA_IDs — renders the union of
  its parts; keeping only the first hint drew one sea area under a
  description naming three. A redelivery of a feature replaces its part
  (`merge_hints`: the newer revision wins a part both carry). Parts are
  capped at `MAX_HINT_PARTS` (256), shedding fingerprint-keyed parts
  first, so a producer without `indexFeature` that keeps redrawing an
  outline cannot grow one area's geometry for the alert's lifetime. Hints
  apply
  only to single-alert documents (with several `<alert>`s the same
  (info, area) position exists in each, so hints are dropped as ambiguous
  and counted as rejected).
  `build_geometry` order:
  inline polygons/circles → `geocode_geometry` lookup → hint → (opt-in)
  notification bbox. `properties.geometry_source` says which
  (`inline|geocode|notification|bbox`). `bbox_fallback` is off by default:
  a bounding box drawn as a warning area misleads; opt in per feed. When
  on, the bbox is scoped like the exact hint — only the `(indexInfo,
  indexArea)` the notification names; a notification with no indices
  (whole-document producers) fills every geometry-less area. Both hints
  are attached to the freshly parsed document BEFORE `merge_hints` meets
  the stored copy (bbox replaceable, exact polygon final): that is what
  lets a newer revision's bbox replace the old one and an exact polygon
  from any notification beat every bbox. Both the lookup file and the
  hints can be configured together.
- `cap_alerts_superseded_total` counts each withdrawn message identity once
  (`superseded_ids` is a bounded union over rebuilds, so a chain link
  dropping out of the loaded set cannot cause a re-count).
- `data_version()` hashes the geometry too (every coordinate, word-wise,
  plus the `geometry_source` property): in WIS2 mode a shape can change
  between rebuilds with everything else identical — even a corrected
  outline with the same vertex count and bbox — and the MVT tile cache /
  Feature ETags key on it.
- **Persistence across restarts (#1000, `src/persist.rs`).** Nothing
  replays the accumulator after a restart (random client id, session expiry,
  `rel=geometry` links dead after ~1 h), so with a state store (`[server]
  state_dir`) the engine snapshots it as one blob under the key
  `<id>.cap` through `ds_core::state` — an `Arc<dyn StateStore>`, never a
  path (the file backend writes `<state_dir>/<id>.cap.state`; see
  `crates/server/CLAUDE.md`): alerts with their hints, both tombstone maps,
  each record's centre-id and each tombstone's `valid_until` (both
  optional: an older snapshot decodes with none), `filling_since` and the warm-up cause; the `data_id` index is
  rebuilt.
  Written on the poll runtime from the 5 s rebuild tick when the source's
  `revision` moved (every ingest, deletion and eviction bumps it), at most
  every five minutes; an unchanged accumulator is rewritten every
  quarter of `warmup`, 5 min–1 h (`ds_core::state::WritePolicy::for_warmup`,
  shared with engine-bufr; the shutdown flush logs its duration and size at
  INFO), so `written_at` tracks when the server was last
  alive; and `shutdown()` always flushes it. `shutdown()` seals the
  accumulator first (`Wis2CapSource::seal`, set under the accumulator
  lock, which `apply_with_hint` and `delete` hold while they check it), so
  the flush holds everything applied and nothing lands after it (#1036).
  Restored by `new_with_state` BEFORE the first catalog build, and the
  restored catalog is published at once (still `connecting` until the
  session is up). Restore applies the CURRENT config: past validity + grace
  at restore time, `status_filter` misses, alerts over the parser's
  per-document budget and hints `geometry_links` / `bbox_fallback` no longer
  allow are dropped; tombstones are pruned as on a rebuild. Anything wrong with the snapshot (unreadable, truncated, another
  `format`/`version`/`collection`, a dangling geometry or area index) rejects
  the WHOLE snapshot: WARN + cold start, and the next write replaces it — a
  partially restored set would claim completeness. Directory/feed sources
  ignore the store. JSON, sorted (same state ⇒ same bytes), hint polygons
  deduplicated into one `geometries` table (MeteoAlarm repeats each zone per
  `<info>` language; restored areas share one `Arc`). The alert structs'
  serde derives ARE the format: a non-additive change to `parser.rs`'s
  `CapAlert`/`CapInfo`/`CapArea`/`CapCircle` bumps `persist::VERSION`.
  Coordinates read back bit for bit, so a restored catalog keeps its
  `data_version`. That needs serde_json's `float_roundtrip` feature, which
  `Cargo.toml` enables: without it a full-precision coordinate can read back
  one ulp off (pinned by `full_precision_coordinates_round_trip_bit_exactly`
  and `meteoalarm_alert_and_zone_polygon_survive_a_restart`).
- **Warm-up health (#1000).** An accumulator that began filling less than
  `[cap.wis2] warmup` (default `PT24H`) ago reports `LiveStatus::WarmingUp`
  — `/health` "warming up after cold start: N alerts received", degraded —
  after every session/capacity check and once loaded; a broker blip inside
  `degrade_after_secs` stays `WarmingUp`, never `ready`. The clock is
  `Wis2CapSource::filling_since`: set by `wis2_loop` the first time the
  subscription is up (`mark_filling`; a reconnect does not restart it) and
  carried in the snapshot, so a restart mid warm-up keeps warming and a
  recent snapshot whose fill began more than `warmup` ago is `ready` at
  once. Without a state store every start is cold.
- **Long outage (#1000).** A snapshot whose `written_at` is more than
  `warmup` before the restore (the server was down that long) keeps its
  restored alerts but restarts the warm-up: `restore_snapshot` clears the
  clock and sets `WarmupCause::LongOutage`, so `/health` says "warming up
  after a long outage: N alerts received" for `warmup` after the
  subscription comes up, and the restore logs a WARN. The restarted
  warm-up is written at the first tick (the writer is not marked restored),
  and the cause travels in the snapshot, so a restart during it keeps the
  wording. The refresh above bounds the error of "down that long" by the
  refresh interval; the shutdown flush makes it exact for a graceful stop.
- **Reload (#1036).** A reload that rebuilds the collection builds the new
  engine while the old one still receives; its build restores only the
  last periodic snapshot. After the reload is accepted the server calls
  `old.shutdown()` (seal, then flush) and `new.take_over(&old)` before the
  new poll loop starts: `export` then `restore` under the new config, the
  same path as a snapshot restore (expired and filtered alerts and
  disallowed hints drop), the warm-up clock and cause kept, then a catalog
  build, so the registry swap serves the whole set. In memory, with or
  without a state store; the new engine's next write replaces the flush.
- If the broker pipeline ends on its own, `wis2_loop` marks the session
  disconnected and respawns it after 30 s — an unchanged-config reload
  reuses the engine, so nothing else would restart it.
- Tests use `CapEngine::refresh_with(|| fixed_time)`: the WIS2 accumulator
  evicts by clock, so a wall-clock `refresh()` empties a catalog built from
  captured documents once they age past `<expires>` + grace (this bit CI
  at 17:16Z). `refresh_with` reads the clock before the load (eviction
  instant) and after it (`as_of`), so `as_of` follows data acquisition.
- **Fixtures** for the offline tests live in `tests/wis2-fixtures/` (NOT
  under `tests/fixtures/` — the directory source lists recursively and
  would pick the CAP XML up as a demo alert).
- Memory (#1307): `memory()` reads figures kept when each part changes:
  the accumulator's in `snapshot()` (a hint polygon several areas share
  counted once), the catalog's in build/`at_time`, the geocode lookup's at
  load. A new owned field in `CapAlert`/`CapInfo`/`CapArea` or `AreaRecord`
  goes into its `HeapSize` impl (`src/memory.rs`, `catalog.rs`).

## Feature model

- **One Feature per `(alert, info, area)`**. Canonical id before URL encoding:
  `cap:{senderByteLength}:{sender}{identifier}.{infoIdx}.{areaIdx}`. The
  sender length makes the prefix unambiguous even with punctuation in either
  identity component, and the ID remains stable when other senders arrive.
  The emitted `Feature.id` is the raw catalog key, usable directly with
  `get_feature`. The Features API percent-encodes it once when building links;
  never pre-encode domain IDs in the engine. Clients follow the advertised
  links rather than inserting raw IDs into paths. Producer identity remains
  unchanged in `properties`.
  Legacy `{identifier}.{infoIdx}.{areaIdx}` URLs still resolve when exactly
  one sender has that ID; ambiguous legacy aliases return 404. Canonical
  IDs take precedence over aliases.
- Multiple `<info>` (languages) and multiple `<area>` per info each fan out.
  `language` config keeps matching `<info>`s (primary-subtag,
  case-insensitive), falling back to the first info. `status_filter`
  (default `["Actual"]`) drops Test/Exercise/Draft before chain resolution
  and WIS2 state mutation; filtered cancellations cannot suppress Actual alerts.
- **Geocode-only areas** (UGC/EMMA_ID/FIPS, no polygon/circle) get geometry
  from the optional `geocode_geometry` lookup — a GeoJSON FeatureCollection
  mapping zone codes → polygons (`geocode_property`, default `"code"`;
  `geocode_value_name` restricts which `<geocode>` valueName resolves, e.g.
  `"EMMA_ID"`). **MeteoAlarm requires this** — its CAP areas are
  geocode-only EMMA_ID zones; without the lookup they render nothing.
  `testdata/cap/emma-fi.geojson` is the Finland EMMA zone set. An area that
  still resolves to nothing becomes a `Geometry::Null` Feature (valid per
  RFC 7946 §3.2; listed, never on the map), counted as `geocode_only` in
  the load log. The lookup file loads once at construction; a bad path is a
  hard `new()` error.
- **Producer `<parameter>`s are top-level properties under their own
  valueName** (CAP §3.2.2 key/value pairs; content is producer-defined).
  MeteoAlarm's `awareness_level` (`"2; yellow; Moderate"`) and
  `awareness_type` (`"1; Wind"`) therefore appear exactly as clients of the
  MeteoAlarm feeds expect them, and the flat shape is what the MVT tag
  encoder and `<property>=value` filters need. A repeated name
  (MeteoAlarm's `impacts`, one per bullet) becomes a List in document
  order. A name that is a standard property (`STANDARD_PROPERTIES`, see
  below) is namespaced `parameter:<valueName>` instead of taking it, even
  on an alert that omits that field. `<eventCode>`s (terse
  system ids: MeteoAlarm `OET` event terms, NWS `SAME`) are always
  namespaced `eventCode:<valueName>`. Values are passed through verbatim —
  the original fields are never normalized. An additional `awareness_type_code`
  property extracts a positive integer prefix from each `awareness_type`
  `code; label` value (nonempty label required); repeated values produce an
  integer list, malformed values add no code. It never infers codes from labels
  or changes their capitalization. Reserve the derived name: a producer's own
  `awareness_type_code` goes under `parameter:awareness_type_code` even when
  no valid derived code exists. Filtering `awareness_type_code=1,3,5` uses the
  shared matcher's numeric alternatives; original text filters stay exact.
- **`filterables` = the fixed schema ∪ the producer names in the data**
  (#1001). `STANDARD_PROPERTIES` in `catalog.rs` lists every name
  `build_properties` can emit from the CAP alert/info/area fields plus the
  derived ones (`active_until`, `radius_km`, `geometry_source`,
  `awareness_type_code`); it is advertised for every catalog, empty or not,
  so `status=Actual&scope=Public` on an empty collection is 200 with zero
  features, never a 400 that comes and goes with the data (a map client's
  warnings layer once got 400s for ~20 min after each restart, until the
  first alert arrived). Producer `<parameter>` / `parameter:*` /
  `eventCode:*` names are added from the held alerts at build time. A new
  standard key in `build_properties` goes into the list too: a
  `debug_assert!` there trips on an unlisted key in any test whose alert
  carries the field, and
  `standard_properties_are_exactly_what_a_complete_alert_emits` catches a
  listed name nothing emits.

## Time semantics

- **Active window** = `[onset ∨ effective ∨ sent,
  expires ∨ (start + default_ttl) ∨ open]`.
- Features `datetime=` selects areas whose window overlaps; no datetime ⇒
  all loaded areas. Map/WMS `TIME` selects areas active at that instant;
  **no TIME ⇒ active now** (the snapshot's `as_of`, advanced each poll so
  expired alerts drop out).
- **WMS TIME shape:** `RasterInfo.times` advertises window boundaries through
  `as_of + 7 days`, plus `as_of`, capped at 256 (`build_times`, computed once
  per catalog). The sorted axis always retains `as_of`. Over the cap, every
  window reaching the axis first gets one instant inside it — its onset,
  latest-uncovered-onset first so overlapping windows share one — and only
  then do the boundaries nearest now fill the rest (#805): a client that
  steps through the list (WMS TIME, the preview slider) must not skip a short
  warning whose own boundaries were trimmed. When even those onsets exceed
  the cap: upcoming before ended, then higher severity, then nearer now.
  Rendering never reads the list (explicit TIME renders exactly), so it is
  metadata only — no cache key depends on it. `MapEngine::default_time()` returns `as_of`:
  WMS/Maps/Tiles and the preview use that default independently of the latest
  advertised time. Never restore the old "last advertised time means now" rule.
- `data_version()` (Feature ETags) hashes record ids + severity + window +
  every property in key order (text, producer parameters, geometry
  provenance) + the geometry — any in-place correction invalidates the
  ETag — but NOT `as_of`, so it stays stable across polls when content is
  unchanged.
- **`MapEngine::content_version()` = `data_version`** (non-zero by
  contract). An alert set is revised in place: a warning published at
  10:00 is active at 09:00 too, so every tile already rendered and cached
  for an explicit `TIME=09:00` was wrong from then on (the preview sends
  the manifest's latest time explicitly, so it froze at whatever had
  arrived at page load). The API layers fold the content version into the
  rendered / meta-tile keys and send a revalidating `Cache-Control`
  instead of `immutable` for explicit-TIME responses; an unchanged rebuild
  keeps the caches warm. Pinned by api-wms's
  `content_version_change_invalidates_rendered_and_metatile_caches`.

## Rendering & extents

- Single layer per collection, parameter `"severity"`, value = CAP severity
  code (Unknown=0, Minor=1, Moderate=2, Severe=3, Extreme=4). Overlaps use
  `Combine::Max` — highest severity wins, order-independent.
- **Per-render cap (#805).** One render draws at most `MAX_RENDER_RECORDS`
  (50 000) areas active at the render instant. Over it, `select_for_render`
  keeps the most severe: a stable sort by descending `severity_code`, so
  equal severities keep record order, then truncation, with a WARN naming
  how many areas were left undrawn. Inactive areas are filtered out first
  and never take a slot. The sort runs only over the cap, so the normal
  path costs nothing extra; `Combine::Max` keeps the pixels independent of
  drawing order either way. Never cut the candidates in storage order:
  that leaves out an arbitrary set, possibly a valid Extreme warning.
- **Deadline.** `render` checks `ds_core::deadline` before it projects each
  area (each world copy drawn), and `fill_polygon` checks it every
  `DEADLINE_CHECK_ROWS` (16) rows of a fill. Past it the render is
  `Err(DeadlineExceeded)`, a 503, never a partly drawn `Ok` tile, which the
  no-TTL caches would keep. The fill's active-edge sweep tests each edge
  only on the rows it spans in view, so a fill costs its edges plus the
  crossings it draws.
- Style: the `cap_severity` builtin colormap (grey→green→yellow→orange→red
  with alpha; codes sit exactly on the 0–4 stops — no inter-code blending).
  Set `[wms] colormap = "cap_severity"`.
- `raster_info()` is O(1) from a prebuilt `Arc<RasterInfo>` in the snapshot.
- **GetFeatureInfo picks (#1100).** `layer_picks_features` is `true`.
  `pick_features` takes `Catalog::query_point` candidates (the point and its
  copies a turn east and west), keeps those `active_at` the pick's time
  (`None` ⇒ `as_of`, as `render`) whose geometry `FeaturePick::hits`, most
  severe first, and answers each item's `PICK_PROPERTIES`. Keep that
  selection the render's.
- `spatial_extent()` = union of resolved geometry bboxes;
  `FeatureEngine::temporal_extent()` = `[min start, max end]` of alert
  windows (open bounds clamp to `as_of`), so the collection JSON advertises
  both extents via `ds_core::ogc_extent::build_extent`.

## Lifecycle

`CapEngine::new` does a best-effort initial load (never fails on an
empty/unreachable source — starts degraded, the poll loop fills in). Wired
in `server/src/admin.rs` (`"cap" => ["features","wms","maps","tiles"]`);
poll loop on `poll_runtime()`; `shutdown()` on reload. Pull-source live
health tracks refresh failures/recovery instead of keeping boot status. Demo:
`collections.d/cap-alerts.toml` over `testdata/cap/`.

Out of scope (follow-ups): XML-DSig verification, per-`event` sub-layers,
conditional-GET feed caching, Global Cache backfill on a cold WIS2 boot. A
cold start (no state store, or no usable snapshot) still begins empty;
`[server] state_dir` carries the set across restarts and the warm-up health
says so while it refills (see "WIS2 mode").
