# ds-wis2 — WMO WIS2 consumer client

Shared by every engine that ingests through WIS2 notifications
(`[collections.cap.wis2]`, `[collections.bufr.wis2]`,
`[collections.grib.wis2]`, whose own `GribWis2Config` gives a `Wis2Config`
and rejects unknown keys). Config struct
`Wis2Config` + `validate_wis2` live in `ds_core::config` (framework-free
serde data); everything with a socket lives here.

## What WIS2 looks like from the consumer side (verified live 2026-09-12)

- Global Brokers (`mqtts://globalbroker.meteo.fr:8883`, `everyone`/
  `everyone`, MQTT v5, QoS 1) relay a GeoJSON **notification** per data
  object. Consumers subscribe to `cache/a/wis2/{centre-id}/data/core/…`;
  `origin/…` carries the producer's own copy (and all `recommended` data,
  which the caches never mirror).
- **Every `data_id` arrives once per Global Cache** — six copies in
  practice, each with `links[rel=canonical]` rewritten to that cache's host,
  all on the producer's own `cache/a/wis2/{centre-id}/…` topic.
  `Dedup` (keyed by centre-id + `data_id`, latest `pubtime` wins; centre-id
  + message `id` for exact redelivery) is not optional. Expect
  `wis2_messages_dropped_total{reason="duplicate"}` ≈ 5× the accepted
  count.
- Small objects (SYNOP BUFR, small CAP) ride **inline** in
  `properties.content` (base64/utf-8/gzip, ≤ 4096 encoded bytes) — no HTTP
  at all. Link-only notifications (us-noaa ship, il-ims, MeteoAlarm CAP) are
  downloaded from `rel=canonical` (fallback `rel=update`); `rel=deletion`
  means "forget `data_id`".
- `properties.integrity` = sha256/384/512 (verified) or sha3-* (accepted,
  counted in `integrity_unverified_total` — no sha3 dependency on purpose);
  either base64 alphabet.
- Producer-specific properties (MeteoAlarm `alertId`/`indexInfo`/
  `indexArea`, `gts`, …) are kept verbatim in `Notification::extra`; this
  crate never interprets them.

## Rules

- **Producer identity is the topic's centre-id** (`Notification::centre`,
  `""` for a topic without the standard shape): the broker routes by topic,
  while `data_id`, `pubtime` and the payload are the producer's own
  statements. A collection may subscribe several centres or a `+` centre
  level, so every WIS2 control decision is bound to it: `Dedup` scopes its
  keys with `Notification::scoped`, engine-bufr's deletion index likewise,
  with its tombstones, and engine-cap binds held alerts and tombstones to
  their centre. A new
  consumer that keys state on `data_id` or deletes, replaces or withdraws
  by it does the same. Never trust a `data_id` prefix or a payload field
  as the producer.
- **`pubtime` is bounded:** one more than `MAX_PUBTIME_SKEW` (1 h) past
  receipt is dropped by `Dedup` before it is recorded
  (`Verdict::FuturePubtime`, `wis2_messages_dropped_total{reason=
  "pubtime"}`), never clamped: a clamp would give each cache copy its own
  receipt-based pubtime, and every copy would then pass as newer. So no
  engine sees a `pubtime` that could order ahead of later notifications
  for longer than the skew; engine-cap checks the same bound again at
  apply.

- **Runtime:** `spawn_pipeline` / `Subscriber::spawn` spawn onto the
  *current* runtime. Call them from an engine's `poll_loop()` (which runs on
  `poll_runtime()`), never from an engine constructor — constructors run on
  the request-serving runtime at boot and on reload.
- **Sessions:** `clean_start = false` + `session_expiry_interval =
  session_expiry_secs` (default 900, cap 86400). A short reconnect resumes
  the QoS-1 backlog; a retired replica's session dies on its own. Client id
  = `{prefix}-{collection}-{8 random hex}` — never a stable id, two replicas
  with the same id evict each other forever. `$share/` filters are rejected
  in config: every replica keeps its own in-memory store and needs the
  whole stream.
- **Subscribe from the event-loop task with `try_subscribe_many` (sync).**
  Awaiting `subscribe()` from the task that drives `EventLoop::poll()`
  deadlocks when the request channel is full.
- **TLS** is built explicitly (`webpki-roots` + the `ring` provider): both
  `ring` (reqwest) and `aws-lc-rs` (object_store) are in the dependency
  graph, so `rustls::ClientConfig::builder()` without a named provider
  panics at connect time; and rumqttc's default config `expect()`s on the
  OS certificate store.
- **Packet size:** rumqttc defaults to 10 KiB and would silently reject
  every notification carrying inline content; we set 1 MiB.
- **Download policy** (`policy.rs`, #1612): https only, DNS-name host (no IP
  literals in any spelling the URL parser reads / localhost / `.local` /
  `.internal`), redirects off, size cap streamed, 30 s per request, name
  lookup and body included.
  - **The address check is the client's resolver** (`CheckedResolver`): one
    lookup per connection, the addresses `is_public` refuses dropped, the
    rest handed to the connector, none left ⇒ a `policy` drop. So the
    address checked is the address connected to, whatever the name answers
    next. Never add a check that resolves on its own, and never give the
    client another way to connect: redirects stay off (an IP literal in a
    `Location` never reaches a resolver) and `no_proxy()` stays on (a proxy
    from `HTTPS_PROXY` would resolve the name itself).
  - `is_public` refuses IANA's special-purpose ranges. IPv6 is by what is
    allowed: 2000::/3 less its reserved parts, plus IPv4-mapped and
    `64:ff9b::/96` as public as the IPv4 address they carry. The latter is
    how an IPv6-only network with DNS64 reaches an IPv4-only cache, so
    keep it. A NAT64 prefix a network picked from its own global space
    looks like any other address and is not recognised.
  - `download_allowlist` switches to strict prefix mode — recommended for
    `origin/` subscriptions (canonical links point at arbitrary producer
    servers). Prefix and link are compared as parsed, the link's dot
    segments resolved; a path with a `..` behind an escaped slash
    (`..%2f`), which some servers decode, is refused. There is deliberately
    **no built-in cache-host allowlist**: the Global Cache hostnames vary
    per cache and change without notice.
- **Files read in place** (`AnnouncedUnder`, #1765): an engine that reads
  the announced file where its own configuration says, as engine-grib does,
  subscribes with `Subscriber::spawn`, which downloads nothing, and turns the
  link into a path below its directory. The policy above guards downloads
  from the link's host; such an engine never connects to that host.
- **Off-filter topics** (`subscriber::Intake`): a `PUBLISH` on a topic none
  of the collection's filters matches is dropped before parsing
  (`reason="topic"`, the first one logged at WARN), since every decision is
  bound to the topic's centre.
- **An `integrity` block that is there but unreadable** (no method, no
  value, not base64) drops the notification as `reason="integrity"`, first
  per centre at WARN, before `Dedup` records it, so another cache's sound
  copy still passes. `null` is no block, and a deletion has no object to
  verify.
- **WCMP2 records** (`records.rs`): `metadata_id` is learned only when its
  centre-id is the topic's.
- **URL cache** (`fetch.rs`, `UrlCache`): a downloaded body is remembered
  by URL for 60 s, so the CAP document a burst of notifications names, or
  a `rel=geometry` link, downloads once. At most 256 bodies and
  `URL_CACHE_MAX_BYTES` (32 MiB) in all per fetcher, oldest out first; a
  body over the budget is not remembered. Expired bodies are dropped on
  every insert, lookup and `resolve`, never only when the cache is full,
  so an inline-only stream releases what a burst of downloads left.
- **No replay across restarts.** A new process is a new session (random
  client id), so whatever an engine accumulated is gone unless it persists
  it: engines snapshot through the server's `ds_core::state::StateStore`
  (`[server] state_dir`, #1000; engine-cap is the reference, engine-bufr
  the second, #1002) and report `LiveStatus::WarmingUp` after a cold start
  or a long outage (`[….wis2] warmup`, parsed here in `Wis2Config`; its
  default is the engine's: PT24H for CAP, the shorter of the collection's
  `retention` and PT24H for BUFR). A reload that rebuilds a collection
  starts a new session as well; the replaced engine's state moves to the
  new one in memory (`take_over`, #1036), and what is published between
  the old engine's shutdown and the new subscription is missed.
- **Backpressure, not drops:** the subscriber→resolver and resolver→engine
  channels are bounded (1024); a slow consumer stops the MQTT read loop and
  the broker queues (2000/client) rather than us losing messages.
- Errors carry URLs and broker details — log them; the `From<Wis2Error>
  for DataServerError` impl maps to the generic `Engine` variant so nothing
  reaches an HTTP client.
- Dedup memory (#1307): `Dedup::heap_bytes()` is O(1), string capacities
  kept on every insert, re-queue, expiry and eviction. The subscriber
  publishes (len, bytes) through `Status::record_dedup` after every accept.
  About 690 B per data id, its keys scoped to the centre-id, about 140 MB
  at `MAX_ENTRIES`.

## Model files (verified live 2026-12-30)

- Of the producers seen on `…/weather/prediction/#`, ca-eccc-msc announces
  one GRIB2 message per file with `cache: false`: every cache copy keeps the
  producer's link and only the notification is repeated. `links[].length`
  and a sha512 are given; `datetime` is null and nothing states the run,
  step, parameter or level except the file name.
- Its links alternate between `dd1.` and `dd2.weather.gc.ca`; `dd.` serves
  the same files. Each file is announced 3 to 4 minutes after its
  `Last-Modified`, about 15 files a second while a run is uploaded.

- int-ecmwf announces its open data (IFS `oper`, about 100 MB and many
  messages a file) with links to `data.ecmwf.int`, `cache: false`, a
  `length`, and `datetime` the run. `pubtime` was about two hours before the
  notification arrived: the release is held back, so never drop on its age.
- uk-metoffice-wmc sends GRIB2 on `core/`, cut into tiles of the globe with
  the valid time in the name, and NetCDF on `recommended/`; cn-cma NetCDF.

## Smoke test

```bash
cargo run -p ds-wis2 --example wis2_tap -- \
  --topic 'cache/a/wis2/+/data/core/weather/surface-based-observations/synop' \
  --seconds 90 --resolve
# expect: connected=true subscribed=true, dropped[duplicate] ≈ 1.5× accepted,
# inline payloads with verified=Some(true), a handful of downloads, 0 policy drops
```

Fixtures in `tests/fixtures/` are real captured messages (`{"topic",
"message"}` wrapper): SMHI SYNOP inline (sha512 verifiable), NOAA ship
link-only, Roshydromet `rel=update`, MeteoAlarm CAP with `rel=geometry`,
IMD CAP inline, an MSC model file with `cache: false`. Re-capture with a paho-mqtt tap if the spec moves.
