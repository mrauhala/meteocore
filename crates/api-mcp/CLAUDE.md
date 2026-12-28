# api-mcp crate — Claude Instructions

Model Context Protocol tools over MeteoCore's tracked storm cells, so a model
can ask about the weather situation directly instead of every client
re-implementing the ranking. Read the root `CLAUDE.md` first — Critical Rules
6/7 and 11 are the ones that shape this crate.

## The auth boundary is the load-bearing part

This is the **first authenticated public route** in MeteoCore. A broken tool
returns a confusing answer; a broken guard publishes every Features collection
to anyone who finds the URL. Rules, all tested:

- **There is no unauthenticated mode.** `[mcp] enabled = true` with no
  resolvable token is a `ServerConfig::validate` error, so the server refuses
  to boot rather than serving `/mcp` open. A default-empty token would make a
  typo publish the endpoint.
- **The token comes from an env var** (`token_env`, default `MCP_TOKEN`),
  never inline — same reasoning as `[postgis] dsn_env`.
- **Comparison is constant-time.** A byte-by-byte compare leaks
  position-of-first-mismatch, which is practical against a token an MCP
  client retries cheaply. The server's `/admin` guard uses the same
  `token_matches`, and a `RateLimiter` of its own for failed attempts
  (#1609).
- **Auth failures are indistinguishable.** Missing and wrong tokens return the
  same body — a distinguishable message is a small oracle.
- **`router()` returns a Router, not the bare transport**, because the guard
  has to wrap it. Mounting `StreamableHttpService` directly would publish an
  unauthenticated endpoint; that's why the signature is shaped this way.
- **Disable takes effect on reload; first-time enable does not.** The route
  is nested once at boot, so `McpAuth` carries an `enabled` flag that
  `do_reload` flips; a disabled endpoint answers 404 (absent, not "wrong
  credential"). A server that booted *without* MCP cannot gain it by reload —
  `do_reload` logs a warning saying so rather than reporting success and
  changing nothing. Token and rate limit are fixed at boot too.
- **An engine error answers by its class** (`query_failed()`, by
  `DataServerError::class()`, #17), as in every API. `BadRequest` and
  `NotFound` are `invalid_params` with the engine's message, which every
  HTTP API returns too and which lets a model self-correct. `Busy` /
  `DeadlineExceeded` are `internal_error("Server busy, try again later")`,
  `SourceUnavailable` the generic `UNAVAILABLE_DESCRIPTION`. `Internal` never
  reaches the client (Critical Rule 11): its Display carries `Storage`/`Io`
  detail — filesystem paths, backend messages — so it is logged and answered
  with the fixed "Query failed", exactly as api-features does at the
  equivalent site. *Parameter* errors are deliberately verbose: they describe
  the caller's own input.
- **The configured token is trimmed**, matching the presented one. An env var
  set from a file or a here-doc carries a trailing newline, and without this
  the two never compare equal and every request 401s with no clue why.
- **Failed auth has its own budget.** Two buckets, not one check before auth:
  a single shared bucket consulted first would let unauthenticated traffic
  exhaust it and lock out the legitimate client — trading a brute-force hole
  for a denial of service. As originally written the limiter only ever saw
  requests that had *already* authenticated, leaving guessing unmetered.
  `rate_limit_per_min = 0` lifts only the authenticated bucket: the failure
  bucket then holds `FAILED_AUTH_PER_MIN` (60), never unlimited (#1609).
- **Rate limiting is global, not per-client.** One shared token means there is
  no client identity to key on, so it caps blast radius rather than
  apportioning fairly. Fixed window, so a burst across a boundary can briefly
  reach 2× — deliberate.

## Why only `engine_type = "nowcast"`

Every data tool resolves the collection and rejects anything that isn't a
nowcast collection. That is two rules at once:

1. **Semantic** — only nowcast serves tracked cells.
2. **Runtime safety** — nowcast's `FeatureEngine` reads an in-memory `ArcSwap`
   snapshot, but a postgis `FeatureEngine` is a sync bridge over a database.
   Calling that from an MCP handler would park a request-serving worker
   (Critical Rule 7). **Widening the tool set means solving that first**, not
   adding a match arm.

`get_collection_info` is included in that rule: it returns config metadata for
any collection but only calls engine methods (`feature_count`,
`temporal_extent`, `sortables`) for cells collections. `feature_count()` on a
postgis engine issues a COUNT against the database.

## Tools

`list_collections`, `get_collection_info`, `get_storm_cells`,
`get_cell_track`. Deliberately narrow — broad access (`query_position`,
`query_area`) needs per-engine bounds and cost controls first.

- `get_storm_cells` is one bounded query: server-side sorting (#605) means
  top-K doesn't mean fetching everything and sorting in the handler.
- **`sort_by` / `order` / `min_significance` exist because the tool advertised
  `sortable_properties` it gave no way to use** (#630) — a capability
  announced and withheld, which is #605's silently-ignored-parameter bug
  inverted. `sort_by` is validated against `engine.sortables()` and an unknown
  key is an error NAMING the valid ones, never a plausible-but-different
  ordering. **`order` without `sort_by` is also an error**, not an ignored
  field: on its own it has nothing to apply to, so accepting it would return
  significance-descending to a caller who asked for ascending — the same
  silent no-op in a smaller box.
- **`min_significance` filters the frame BEFORE `limit` cuts it** (#652).
  Filtering the page instead made "every cell at or above 0.3" unanswerable
  once more than `limit` qualified, and under `sort_by` a page could hold
  none of the qualifying cells. The engine's property filters are
  exact-match only, so the floor cannot ride in the `FeatureQuery`: a floor
  reads the whole frame in the requested order, capped at
  `MAX_CELLS_CHECKED_FOR_FLOOR` (1000; a convective day is ~170), and past
  the cap the note says the counts are partial. `matching_min_significance`
  and `below_min_significance` count the frame, not the page, and both are
  null when no floor was set, so they never read as "nothing was filtered".
- **An `at` after the newest frame is flagged, not an error** (#652). The
  engine serves the newest frame at or before `at`, so a future `at` gets
  the newest frame. `requested_time_after_newest_frame` says so and the note
  names that frame, since otherwise `observed` < `at` was the only hint and
  a model could present 08:25 as the 09:00 situation. It is the counterpart
  of `no_frame_for_requested_time` for an `at` before retention.
  `observed` names the frame served; a quiet frame has no cell to carry it,
  so when the request resolved to the newest frame it comes from the
  retained window's end.
- The default is unchanged and should stay: no `sort_by` means most
  significant first, which is what a caller almost always wants.
- `get_cell_track` walks the engine's own frame list
  (`FeatureEngine::available_times`, one instant per retained snapshot)
  newest first, and looks the id up in each frame with
  `FeatureEngine::get_feature_at` (#646). **No cadence is assumed**, and a
  frame with **zero** cells is an ordinary step. The walk used to probe one
  minute at a time, because a quiet frame has no cell to carry its
  `observed`. Its 200-probe budget then made a cell behind ~200 quiet minutes
  unreachable inside ~240 minutes of retention. It also read each frame as a
  1000-cell page, so a cell past the page was reported missing. Neither
  bound exists now. `samples` counts every frame walked, quiet ones
  included, capped at `MAX_TRACK_SAMPLES` = the full retention.
  `stopped_because` is `reached_earliest_retained_frame` or
  `samples_reached`, and only the first licenses the note "not present in
  any retained frame".
- **`get_cell_track`'s `properties` cuts each frame to the named ones**
  (#652), since 24 frames of ~35 properties fill a context. `id`, `lon`,
  `lat` and `observed` always stay. A name no walked frame has is an error
  listing the ones they have, never a missing key: absent means "source not
  configured", which a misspelling must not read as. So is an empty list.
  With an empty history there is nothing to check a name against.

## Writing for a model, not a person

- **Error messages name the collections that would work.** A wrong guess then
  self-corrects on the next call instead of becoming an apology to the user.
- **The server instructions carry the hallucination guards** — significance is
  a ranking heuristic and not a warning, report only values present in the
  response, null means unknown not zero, cells never forecast. A test asserts
  the "not an official warning" phrasing survives, because losing it is a
  silent correctness regression, not a cosmetic one.
- **`get_storm_cells` repeats the disclaimer in its own response**, so a model
  summarizing one call in isolation still sees it.
- **Null is passed through as null.** Flattening it to `false`/`0` would let a
  model state something untrue about a frame where a join was skipped.
- **Records pass through as objects, sign intact.** `significance_contributions`
  is a list of `{term, value}` (#650); a negative value is a reason the cell
  ranked LOWER. A bare `significance_reasons` list read `["clutter", …]` as
  reasons a cell ranked high, which is why the tool description points at
  the signed values.

## Gotchas

- **The transport validates the `Host` header against an allowlist**, not
  merely requires one — rmcp defaults to `localhost`/`127.0.0.1`/`::1`, so a
  deployment behind ANY reverse proxy answers 403 to every request until its
  public host is added. `allowed_hosts()` derives it from `base_url`;
  `[mcp] allowed_hosts` overrides for a proxy presenting another name.
  **This shipped broken**, because the smoke test ran against `127.0.0.1` —
  which the default allows. The integration tests now speak to a public
  hostname for exactly that reason; do not "simplify" them back to
  localhost.
- Responses are SSE-framed (`data: {...}`) whenever the client accepts
  `text/event-stream`, which MCP clients must. Tests unwrap it.
- A **session** client needs the `initialize` handshake plus the
  `initialized` notification before any other method; a test helper that
  builds a fresh app per call loses the session. **A request declaring
  protocol 2026-07-28 needs neither** (#1050): rmcp serves it per request,
  without a session, even in the default legacy session mode we keep. It
  must carry the version in `_meta` and in a matching
  `MCP-Protocol-Version` header, `clientCapabilities` in `_meta`, and the
  `Mcp-Method` / `Mcp-Name` headers, or it is a 400. The bearer guard and
  the Host allowlist still apply to it. A tool's argument error there is
  HTTP 200 with -32602, as on the session path. An `initialize` asking for
  2026-07-28 opens a 2025-11-25 session. rmcp minors keep changing this
  path; `tests/mcp_tests.rs` pins it.
- Argument errors surface as JSON-RPC `invalid_params` rather than
  `isError: true` tool content. Both reach the client; the result channel
  would be marginally better for model self-correction. Revisit if models are
  observed failing to retry.
- MCP state is **derived from the Features registry**, not loaded separately —
  a second source would only be a way for the two to disagree after a reload.
  `do_reload` re-derives it right after swapping Features state.
