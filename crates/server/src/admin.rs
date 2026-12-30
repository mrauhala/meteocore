use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, RwLock};
use std::time::Instant;

use arc_swap::ArcSwap;
use axum::extract::{MatchedPath, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::Json;
use prometheus::core::{Collector, MetricVec, MetricVecBuilder};
use prometheus::{
    CounterVec, Encoder, Gauge, GaugeVec, HistogramOpts, HistogramVec, IntCounter, IntCounterVec,
    IntGauge, IntGaugeVec, Opts, Registry, TextEncoder,
};
use serde::Serialize;
use serde_json::json;
use tracing::info;

use api_edr::handlers::EdrState;
use api_features::handlers::FeaturesState;
use api_maps::MapsState;
use api_tiles::TilesState;
use api_wms::WmsState;
use ds_core::config::{CollectionConfig, StyleBundle};

// ---------------------------------------------------------------------------
// Prometheus metrics (global)
// ---------------------------------------------------------------------------

pub(crate) static REGISTRY: LazyLock<Registry> = LazyLock::new(Registry::new);

/// Build and register a plain `IntGauge`.
fn int_gauge(name: &str, help: &str) -> IntGauge {
    let gauge = IntGauge::new(name, help).unwrap();
    REGISTRY.register(Box::new(gauge.clone())).unwrap();
    gauge
}

/// Drops the series of the collections it is given from one family.
type SeriesPruner = Box<dyn Fn(&HashSet<&str>) + Send + Sync>;

/// Every family labelled by `collection`, by name, with its pruner
/// ([`prune_collection_series`], #1307).
static COLLECTION_FAMILIES: Mutex<Vec<(String, SeriesPruner)>> = Mutex::new(Vec::new());

/// Register a family labelled by `collection`. Its series stay until a
/// reload removes their collection, which drops them, whatever its other
/// labels ([`prune_collection_series`]); a rebuilt collection keeps them.
pub(crate) fn per_collection<T: MetricVecBuilder + 'static>(family: MetricVec<T>) -> MetricVec<T> {
    REGISTRY.register(Box::new(family.clone())).unwrap();
    let name = family.desc()[0].fq_name.clone();
    let pruned = family.clone();
    COLLECTION_FAMILIES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push((name, Box::new(move |removed| drop_series(&pruned, removed))));
    family
}

/// Remove every series of `family` whose `collection` is in `removed`.
fn drop_series<T: MetricVecBuilder>(family: &MetricVec<T>, removed: &HashSet<&str>) {
    for metrics in family.collect() {
        for metric in metrics.get_metric() {
            let labels: HashMap<&str, &str> = metric
                .get_label()
                .iter()
                .map(|l| (l.name(), l.value()))
                .collect();
            if labels
                .get("collection")
                .is_some_and(|c| removed.contains(c))
            {
                // Err = removed meanwhile by a concurrent prune.
                let _ = family.remove(&labels);
            }
        }
    }
}

/// Drop every per-collection series of the collections a reload removed:
/// their last values would stay on `/metrics` forever, and in every sum
/// over the family (#1307). Under the scrape's counter-state lock, after
/// the engine lists were swapped: a scrape that read the old lists has
/// finished, and the next reads the new ones. Their counter state goes
/// too, so a collection added again starts from its new engine's counts.
fn prune_collection_series(removed: &HashSet<&str>) {
    if removed.is_empty() {
        return;
    }
    let mut counter_state = CACHE_COUNTER_STATE
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    counter_state.forget(removed);
    ds_storage::forget_retryable_responses(removed.iter().copied());
    ds_storage::forget_failovers(removed.iter().copied());
    ds_storage::forget_refused_listings(removed.iter().copied());
    for (_, prune) in COLLECTION_FAMILIES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
    {
        prune(removed);
    }
}

/// A Prometheus counter fed from a *cumulative* in-process value: each
/// [`Self::feed`] emits the delta since the last observed value. A backward
/// step (the underlying cache was replaced on reload, resetting its counters)
/// rebaselines without emitting a spike (`saturating_sub` → delta 0).
struct DeltaCounter {
    counter: IntCounter,
    last: AtomicU64,
}

impl DeltaCounter {
    fn new(name: &str, help: &str) -> Self {
        Self::with_opts(Opts::new(name, help))
    }

    /// One series of a labelled family: the counter carries `label="value"`
    /// as a constant label, and its sibling series register under the same
    /// name and help with the other values (the registry merges them).
    fn labelled(name: &str, help: &str, label: &str, value: &str) -> Self {
        Self::with_opts(Opts::new(name, help).const_label(label, value))
    }

    fn with_opts(opts: Opts) -> Self {
        let counter = IntCounter::with_opts(opts).unwrap();
        REGISTRY.register(Box::new(counter.clone())).unwrap();
        DeltaCounter {
            counter,
            last: AtomicU64::new(0),
        }
    }

    /// Emit `cumulative - last_seen` (clamped at 0) and remember `cumulative`.
    /// The atomic `swap` keeps concurrent scrapes correct: however feeds
    /// interleave, each increment is emitted exactly once. Always called
    /// (even with delta 0) so the `LazyLock` family registers on the first
    /// scrape and dashboards see the series before any traffic.
    fn feed(&self, cumulative: u64) {
        let prev = self.last.swap(cumulative, Ordering::Relaxed);
        self.counter.inc_by(cumulative.saturating_sub(prev));
    }
}

/// One byte-bounded cache's standard `/metrics` family (#480): delta-tracked
/// `{prefix}_hits_total` / `{prefix}_misses_total` counters plus
/// `{prefix}_bytes` / `{prefix}_capacity_bytes` gauges, and optionally
/// `{prefix}_entries`. Help strings are derived from `display` (the human
/// name, first letter uppercased for the hits/misses text) with optional
/// parenthetical notes — matching the previously hand-written families
/// byte-for-byte.
struct CacheMetricSet {
    hits: DeltaCounter,
    misses: DeltaCounter,
    bytes: IntGauge,
    capacity: IntGauge,
    entries: Option<IntGauge>,
    churn: ChurnMetricSet,
    /// The churn the last scrape fed.
    churn_seen: Mutex<ds_cache::Churn>,
}

impl CacheMetricSet {
    fn new(
        prefix: &str,
        display: &str,
        hits_note: Option<&str>,
        misses_note: Option<&str>,
        with_entries: bool,
    ) -> Self {
        let capitalized = {
            let mut chars = display.chars();
            match chars.next() {
                Some(f) => f.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        };
        let note = |n: Option<&str>| n.map(|n| format!(" ({n})")).unwrap_or_default();
        CacheMetricSet {
            hits: DeltaCounter::new(
                &format!("{prefix}_hits_total"),
                &format!("{capitalized} hits{}", note(hits_note)),
            ),
            misses: DeltaCounter::new(
                &format!("{prefix}_misses_total"),
                &format!("{capitalized} misses{}", note(misses_note)),
            ),
            bytes: int_gauge(
                &format!("{prefix}_bytes"),
                &format!("Bytes currently held in the {display}"),
            ),
            capacity: int_gauge(
                &format!("{prefix}_capacity_bytes"),
                &format!("Configured {display} capacity in bytes"),
            ),
            entries: with_entries.then(|| {
                int_gauge(
                    &format!("{prefix}_entries"),
                    &format!("Number of entries currently in the {display}"),
                )
            }),
            churn: ChurnMetricSet::new(
                &format!("{prefix}_evictions_total"),
                &format!("{prefix}_evicted_bytes_total"),
                &format!("{prefix}_inserted_bytes_total"),
                &format!("{prefix}_refused_total"),
                &format!("{prefix}_ghost_hits_total"),
                &format!("{prefix}_fills_total"),
                &format!("{prefix}_fill_seconds_total"),
                &capitalized,
                false,
            ),
            churn_seen: Mutex::new(ds_cache::Churn::default()),
        }
    }

    /// Feed one scrape's snapshot. `entries` only lands if the set was built
    /// `with_entries`.
    fn update(&self, m: ds_cache::CacheMetrics, entries: Option<u64>) {
        self.hits.feed(m.hits);
        self.misses.feed(m.misses);
        self.bytes.set(m.bytes as i64);
        self.capacity.set(m.capacity_bytes as i64);
        if let (Some(gauge), Some(n)) = (&self.entries, entries) {
            gauge.set(n as i64);
        }
        let mut seen = self.churn_seen.lock().unwrap_or_else(|e| e.into_inner());
        self.churn.update(&[], m.churn, &mut seen);
    }
}

/// One cache family's churn (#1308): `{prefix}_evictions_total{ring}`,
/// `{prefix}_evicted_bytes_total`, `{prefix}_inserted_bytes_total`,
/// `{prefix}_refused_total`, for a cache with a ghost ring,
/// `{prefix}_ghost_hits_total{depth}`, and its fills with their time
/// (#1314), `{prefix}_fills_total` and `{prefix}_fill_seconds_total`: over
/// each other, the cache's miss cost. A per-collection family leads with a
/// `collection` label and registers [`per_collection`], so a reload that
/// removes a collection drops its series. Fed from cumulative
/// [`ds_cache::Churn`] snapshots against the caller's last-seen one: a
/// backward step (a replaced cache) rebaselines without a spike, as the hit
/// and miss counters do. Every feed touches every series but the ghost
/// ones, which a cache without a ring never has.
struct ChurnMetricSet {
    evictions: IntCounterVec,
    evicted_bytes: IntCounterVec,
    inserted_bytes: IntCounterVec,
    refused: IntCounterVec,
    ghost_hits: IntCounterVec,
    fills: IntCounterVec,
    fill_seconds: CounterVec,
}

impl ChurnMetricSet {
    /// `display` names the cache in the help texts; the families carry a
    /// `collection` label when `by_collection`. Every name is passed as a
    /// literal from its builder's body, which the dashboard check reads.
    #[allow(clippy::too_many_arguments)]
    fn new(
        evictions: &str,
        evicted_bytes: &str,
        inserted_bytes: &str,
        refused: &str,
        ghost_hits: &str,
        fills: &str,
        fill_seconds: &str,
        display: &str,
        by_collection: bool,
    ) -> Self {
        let collection: &[&str] = if by_collection { &["collection"] } else { &[] };
        let fill_seconds = CounterVec::new(
            Opts::new(
                fill_seconds,
                format!(
                    "{display}: time its fills took, a missed entry computed, read or fetched \
                     until inserted; failed fills not counted. Over the fills, the cache's miss \
                     cost (#1314)"
                ),
            ),
            collection,
        )
        .unwrap();
        let fill_seconds = if by_collection {
            per_collection(fill_seconds)
        } else {
            REGISTRY.register(Box::new(fill_seconds.clone())).unwrap();
            fill_seconds
        };
        ChurnMetricSet {
            evictions: churn_family(
                evictions,
                &format!(
                    "{display}: entries evicted. ring: cold = never read since inserted, once \
                     the cache is full; hot = read since. Refused inserts and replaced values \
                     are not evictions"
                ),
                &["ring"],
                by_collection,
            ),
            evicted_bytes: churn_family(
                evicted_bytes,
                &format!("{display}: bytes of the entries evicted"),
                &[],
                by_collection,
            ),
            inserted_bytes: churn_family(
                inserted_bytes,
                &format!(
                    "{display}: bytes admitted for keys not resident. Turnover per hour is \
                     its rate × 3600 over the capacity"
                ),
                &[],
                by_collection,
            ),
            refused: churn_family(
                refused,
                &format!("{display}: inserts refused, heavier than a shard's hot target"),
                &[],
                by_collection,
            ),
            ghost_hits: churn_family(
                ghost_hits,
                &format!(
                    "{display}: misses of a key evicted within depth × the capacity, \
                     cumulative over depths: the hits a cache 1.5, 2 or 3 times as large \
                     would have had. Only caches with a ghost ring"
                ),
                &["depth"],
                by_collection,
            ),
            fills: churn_family(
                fills,
                &format!(
                    "{display}: fills that produced a value, each a missed entry computed, read \
                     or fetched; failed fills and callers waiting for another's are not \
                     counted (#1314)"
                ),
                &[],
                by_collection,
            ),
            fill_seconds,
        }
    }

    /// Feed one scrape's snapshot of the cache labelled `labels` (none for a
    /// process-wide family, its collection for a per-collection one), whose
    /// previous snapshot is `seen`. Returns what changed since.
    fn update(
        &self,
        labels: &[&str],
        churn: ds_cache::Churn,
        seen: &mut ds_cache::Churn,
    ) -> ds_cache::Churn {
        let delta = churn.since(seen).unwrap_or(ds_cache::Churn {
            ghost_hits: churn.ghost_hits.map(|_| [0; 3]),
            ..ds_cache::Churn::default()
        });
        *seen = churn;
        let inc = |family: &IntCounterVec, extra: &[&str], by: u64| {
            let values: Vec<&str> = labels.iter().chain(extra).copied().collect();
            family.with_label_values(&values).inc_by(by);
        };
        inc(&self.evictions, &["cold"], delta.evicted_cold);
        inc(&self.evictions, &["hot"], delta.evicted_hot);
        inc(&self.evicted_bytes, &[], delta.evicted_bytes);
        inc(&self.inserted_bytes, &[], delta.inserted_bytes);
        inc(&self.refused, &[], delta.refused);
        if let Some(hits) = delta.ghost_hits {
            for (depth, hits) in ds_cache::GHOST_DEPTHS.iter().zip(hits) {
                inc(&self.ghost_hits, &[depth], hits);
            }
        }
        inc(&self.fills, &[], delta.fills);
        self.fill_seconds
            .with_label_values(labels)
            .inc_by(delta.fill_nanos as f64 / 1e9);
        delta
    }
}

/// One family of a [`ChurnMetricSet`], labelled `extra` after a leading
/// `collection` when `by_collection`, which also registers it
/// [`per_collection`].
fn churn_family(name: &str, help: &str, extra: &[&str], by_collection: bool) -> IntCounterVec {
    let collection: &[&str] = if by_collection { &["collection"] } else { &[] };
    let labels: Vec<&str> = collection.iter().chain(extra).copied().collect();
    let family = IntCounterVec::new(Opts::new(name, help), &labels).unwrap();
    if by_collection {
        per_collection(family)
    } else {
        REGISTRY.register(Box::new(family.clone())).unwrap();
        family
    }
}

static HTTP_REQUESTS_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let counter = IntCounterVec::new(
        Opts::new("http_requests_total", "Total HTTP requests"),
        &["method", "path", "status", "api"],
    )
    .unwrap();
    REGISTRY.register(Box::new(counter.clone())).unwrap();
    counter
});

/// Latency buckets of the request and render histograms. They include
/// 1.5/2/3/4 between 1s and 5s: without them, any request in (1, 5] is
/// linearly interpolated by histogram_quantile across that wide bucket, so a
/// handful of ~1.5s requests at low traffic read as a ~4-5s p99 in Grafana.
/// 10s separates genuine >5s outliers from the merely-slow.
const LATENCY_BUCKETS: [f64; 15] = [
    0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 1.5, 2.0, 3.0, 4.0, 5.0, 10.0,
];

/// Buckets for a render's phases. A warm view's assembly, palette scan and
/// encode each take 0.5–15 ms, where [`LATENCY_BUCKETS`] has three bounds;
/// queue and engine waits reach the render deadline.
const RENDER_PHASE_BUCKETS: [f64; 18] = [
    0.0005, 0.001, 0.002, 0.003, 0.005, 0.0075, 0.01, 0.015, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.0,
    3.0, 5.0, 10.0,
];

/// [`RENDER_PHASE_BUCKETS`] cut to CPU work on one image, whose histogram
/// has up to 70 label sets.
const RENDER_IMAGE_BUCKETS: [f64; 11] = [
    0.0005, 0.001, 0.002, 0.003, 0.005, 0.0075, 0.01, 0.015, 0.025, 0.05, 0.25,
];

static HTTP_REQUEST_DURATION: LazyLock<HistogramVec> = LazyLock::new(|| {
    let histogram = HistogramVec::new(
        HistogramOpts::new(
            "http_request_duration_seconds",
            "HTTP request duration in seconds",
        )
        .buckets(LATENCY_BUCKETS.to_vec()),
        &["method", "path", "api"],
    )
    .unwrap();
    REGISTRY.register(Box::new(histogram.clone())).unwrap();
    histogram
});

/// Raster render latency by API, collection and outcome (#466). One `/wms`
/// request histogram hid which collection owned the tail, and its cache hits
/// buried the cold renders past p99 (#248). Fed by the `RenderTiming`
/// extension the WMS/Maps/Tiles handlers attach; `collection` is a registry
/// id, and a reload drops the series of collections it removes
/// ([`prune_render_duration`]).
static RENDER_DURATION: LazyLock<HistogramVec> = LazyLock::new(|| {
    let histogram = HistogramVec::new(
        HistogramOpts::new(
            "render_duration_seconds",
            "WMS GetMap, Maps map and Tiles map-tile render latency in seconds, from the \
             rendered-cache lookup to the response. outcome: hit = rendered-cache hit, \
             assembled = WMS view from cached meta-tiles, cold = engine read",
        )
        .buckets(LATENCY_BUCKETS.to_vec()),
        &["api", "collection", "outcome"],
    )
    .unwrap();
    per_collection(histogram)
});

/// Where served raster renders spend their time (#147), by API and phase:
/// `queue` (memory + render-slot admission), `engine` (`get_raster_tile`),
/// `colorize` (values to pixels), `assemble` (WMS: pixels copied out of
/// meta-tiles, layers drawn over each other), `palette` (PNG: background and
/// palette scan) and `encode` (the image encoder). Fed from the phases in the same `RenderTiming` extension; a hit
/// runs none. No `collection` label: queue wait is a property of the shared
/// render slots, the per-collection tail is already `render_duration_seconds`,
/// and the fixed labels need no reload pruning.
static RENDER_PHASE: LazyLock<HistogramVec> = LazyLock::new(|| {
    let histogram = HistogramVec::new(
        HistogramOpts::new(
            "render_phase_seconds",
            "WMS GetMap, Maps map and Tiles map-tile render time per phase in seconds, for \
             renders that ran it. phase: queue = memory + render-slot admission, engine = \
             engine get_raster_tile, colorize = values to pixels (colormap, composite, \
             contours), assemble = WMS pixels copied out of meta-tiles and layers drawn over \
             each other, palette = PNG background and palette scan, encode = image encoder",
        )
        .buckets(RENDER_PHASE_BUCKETS.to_vec()),
        &["api", "phase"],
    )
    .unwrap();
    REGISTRY.register(Box::new(histogram.clone())).unwrap();
    histogram
});

/// The phases that work on the output image, by what it was encoded as and
/// its size class, for every render that encoded one. No `api` label: a
/// phase means the same in each, and `render_phase_seconds` splits them.
/// Every label is a fixed list (`ds_render::EncodedFormat`,
/// `RenderedImage::SIZE_CLASSES`): at most 70 label sets, as JPEG and WebP
/// have no `palette`.
static RENDER_IMAGE: LazyLock<HistogramVec> = LazyLock::new(|| {
    let histogram = HistogramVec::new(
        HistogramOpts::new(
            "render_image_seconds",
            "Render time of the phases colorize, assemble, palette and encode \
             (render_phase_seconds) in seconds, for renders that encoded an image, by format \
             (png8 = up to 256 colours, png_rgba = PNG past them, jpeg, webp) and output size \
             in megapixels",
        )
        .buckets(RENDER_IMAGE_BUCKETS.to_vec()),
        &["phase", "format", "megapixels"],
    )
    .unwrap();
    REGISTRY.register(Box::new(histogram.clone())).unwrap();
    histogram
});

/// How many meta-tiles one WMS view took from where, which the process-wide
/// `metatile_cache_{hits,misses}_total` cannot say: one sample per source
/// and served meta-tiled view, zeros included.
static WMS_VIEW_TILES: LazyLock<HistogramVec> = LazyLock::new(|| {
    let histogram = HistogramVec::new(
        HistogramOpts::new(
            "wms_view_tiles",
            "Meta-tiles covering one served meta-tiled WMS GetMap, summed over its layers. \
             source: cached = in the meta-tile cache, colorized = rendered and colourised for \
             this view, empty = rendered and all nodata",
        )
        .buckets(vec![
            0.0, 1.0, 2.0, 4.0, 8.0, 16.0, 32.0, 64.0, 128.0, 256.0,
        ]),
        &["source"],
    )
    .unwrap();
    REGISTRY.register(Box::new(histogram.clone())).unwrap();
    histogram
});

/// WMS GetMaps answered with the red error tile and HTTP 200 (#280), by
/// collection and reason (#1375): no status code counts them. Fed by the
/// `api_wms::ErrorTile` extension; `collection` is a registry id like
/// `render_duration_seconds`'s, and `reason` one of
/// `api_wms::ERROR_TILE_REASONS`. A reload drops the series of the
/// collections it removes ([`prune_render_duration`]).
static WMS_ERROR_TILES: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let counter = IntCounterVec::new(
        Opts::new(
            "wms_error_tiles_total",
            "WMS GetMap responses that served the red error tile with HTTP 200 for a failed \
             render. reason: not_found = the data was gone, invalid_request = the engine \
             refused the request, storage = a source read failed, internal = any other",
        ),
        &["collection", "reason"],
    )
    .unwrap();
    per_collection(counter)
});

/// Refused admin requests (#1609): guessing shows here, and its throttling
/// as `rate_limited`. Both series exist from boot.
static ADMIN_AUTH_FAILURES: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let counter = IntCounterVec::new(
        Opts::new(
            "admin_auth_failures_total",
            "Admin requests refused for a missing or wrong token. outcome: unauthorized = \
             answered 401, rate_limited = answered 429 once the budget of failed attempts \
             was spent",
        ),
        &["outcome"],
    )
    .unwrap();
    for outcome in ["unauthorized", "rate_limited"] {
        counter.with_label_values(&[outcome]);
    }
    REGISTRY.register(Box::new(counter.clone())).unwrap();
    counter
});

/// The `(api, collection)` pairs a raster API serves, keyed like the
/// `render_duration_seconds` labels.
fn render_label_sets(
    wms: &WmsState,
    maps: &MapsState,
    tiles: &TilesState,
) -> std::collections::HashSet<(&'static str, String)> {
    let wms = wms.engines.keys().map(|id| ("wms", id.clone()));
    let maps = maps.engines.keys().map(|id| ("maps", id.clone()));
    let tiles = tiles.map_engines.keys().map(|id| ("tiles", id.clone()));
    wms.chain(maps).chain(tiles).collect()
}

/// Drop the render-latency series of every `(api, collection)` served
/// `before` a reload but not after it (#446), and a WMS collection's error
/// tile counts (#1375): a removed collection must not keep reporting its
/// last histogram forever. Outcomes and reasons are fixed sets, so no
/// series enumeration is needed.
fn prune_render_duration(
    before: &std::collections::HashSet<(&'static str, String)>,
    after: &std::collections::HashSet<(&'static str, String)>,
) {
    for (api, collection) in before.difference(after) {
        for outcome in ds_executor::RenderOutcome::ALL {
            // Err = no such series (never rendered with that outcome).
            let _ =
                RENDER_DURATION.remove_label_values(&[*api, collection.as_str(), outcome.as_str()]);
        }
        if *api == "wms" {
            for reason in api_wms::ERROR_TILE_REASONS {
                // Err = no such series.
                let _ = WMS_ERROR_TILES.remove_label_values(&[collection.as_str(), reason]);
            }
        }
    }
}

static COLLECTIONS_TOTAL: LazyLock<IntGauge> = LazyLock::new(|| {
    let gauge = IntGauge::new("collections_total", "Total configured collections").unwrap();
    REGISTRY.register(Box::new(gauge.clone())).unwrap();
    gauge
});

// Process + allocator memory (#493). RSS/swap come from /proc/self/status
// (Linux only; the series stay 0 elsewhere). The jemalloc_* gauges expose the
// allocator's own accounting so the fragmentation multiplier is visible in
// prod: `allocated` = live bytes the application holds, `resident` = physical
// pages jemalloc keeps — resident far above allocated means allocator
// retention (the glibc failure mode this deployment hit was ~3×).
static PROCESS_MEM_GAUGES: LazyLock<[IntGauge; 2]> = LazyLock::new(|| {
    let mk = |name: &str, help: &str| {
        let g = IntGauge::new(name, help).unwrap();
        REGISTRY.register(Box::new(g.clone())).unwrap();
        g
    };
    [
        mk(
            "process_resident_memory_bytes",
            "Resident set size (VmRSS) of the server process",
        ),
        mk(
            "process_swap_memory_bytes",
            "Swapped-out anonymous memory (VmSwap) of the server process",
        ),
    ]
});

/// When this process started, as Prometheus's standard family has it: the
/// uptime that turns the cumulative counters into rates per hour, so "no
/// demand yet" reads apart from "ineffective" (#1307).
static PROCESS_START_TIME: LazyLock<Gauge> = LazyLock::new(|| {
    let gauge = Gauge::new(
        "process_start_time_seconds",
        "Start time of the process since the Unix epoch, in seconds",
    )
    .unwrap();
    REGISTRY.register(Box::new(gauge.clone())).unwrap();
    gauge
});

/// Seconds since the Unix epoch when [`record_process_start`] ran.
static PROCESS_STARTED: std::sync::OnceLock<f64> = std::sync::OnceLock::new();

fn unix_now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |since| since.as_secs_f64())
}

/// Remember now as the process start, for `process_start_time_seconds`.
/// `main` calls it first thing; without it (tests) the first scrape's time
/// stands in.
pub fn record_process_start() {
    PROCESS_STARTED.get_or_init(unix_now);
}

#[cfg(not(target_env = "msvc"))]
static JEMALLOC_GAUGES: LazyLock<[IntGauge; 5]> = LazyLock::new(|| {
    let mk = |name: &str, help: &str| {
        let g = IntGauge::new(name, help).unwrap();
        REGISTRY.register(Box::new(g.clone())).unwrap();
        g
    };
    [
        mk(
            "jemalloc_allocated_bytes",
            "Bytes in live allocations (application-held)",
        ),
        mk(
            "jemalloc_active_bytes",
            "Bytes in active pages backing allocations (>= allocated; gap = internal fragmentation)",
        ),
        mk(
            "jemalloc_resident_bytes",
            "Physical bytes jemalloc keeps mapped (>= active; gap = dirty pages awaiting decay)",
        ),
        mk(
            "jemalloc_mapped_bytes",
            "Total bytes in jemalloc extent mappings",
        ),
        mk(
            "jemalloc_retained_bytes",
            "Virtual address space retained for reuse (not physically backed)",
        ),
    ]
});

/// The process and allocator memory one read of the gauges below found,
/// by gauge name; `None` where it could not be read (RSS and swap off
/// Linux).
#[derive(Debug, Clone, Default)]
pub(crate) struct MemoryReading(pub Vec<(&'static str, Option<u64>)>);

/// Refresh the process/allocator memory gauges and return what they read.
/// Called per `/metrics` scrape.
fn update_memory_gauges() -> MemoryReading {
    // Touch the family even where /proc is unavailable so dashboards see the
    // series (it just stays 0 off-Linux).
    LazyLock::force(&PROCESS_MEM_GAUGES);
    let mut reading = MemoryReading::default();
    #[allow(unused_mut)] // Assigned on Linux only.
    let mut process: [Option<u64>; 2] = [None, None];
    #[cfg(target_os = "linux")]
    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        let kb = |key: &str| -> Option<i64> {
            let line = status.lines().find(|l| l.starts_with(key))?;
            line.split_whitespace().nth(1)?.parse::<i64>().ok()
        };
        if let Some(rss_kb) = kb("VmRSS:") {
            PROCESS_MEM_GAUGES[0].set(rss_kb * 1024);
            process[0] = u64::try_from(rss_kb * 1024).ok();
        }
        if let Some(swap_kb) = kb("VmSwap:") {
            PROCESS_MEM_GAUGES[1].set(swap_kb * 1024);
            process[1] = u64::try_from(swap_kb * 1024).ok();
        }
    }
    reading.0.extend([
        ("process_resident_memory_bytes", process[0]),
        ("process_swap_memory_bytes", process[1]),
    ]);

    #[cfg(not(target_env = "msvc"))]
    {
        use tikv_jemalloc_ctl::{epoch, stats};
        // Stats are snapshotted inside jemalloc; advancing the epoch refreshes
        // them before reading.
        let advanced = epoch::advance().is_ok();
        let names = [
            "jemalloc_allocated_bytes",
            "jemalloc_active_bytes",
            "jemalloc_resident_bytes",
            "jemalloc_mapped_bytes",
            "jemalloc_retained_bytes",
        ];
        let stats: [Option<usize>; 5] = if advanced {
            [
                stats::allocated::read().ok(),
                stats::active::read().ok(),
                stats::resident::read().ok(),
                stats::mapped::read().ok(),
                stats::retained::read().ok(),
            ]
        } else {
            [None; 5]
        };
        for ((gauge, name), value) in JEMALLOC_GAUGES.iter().zip(names).zip(stats) {
            if let Some(v) = value {
                gauge.set(v as i64);
            }
            reading.0.push((name, value.map(|v| v as u64)));
        }
    }
    reading
}

// The memory plan (#1306): one series per cache and admission budget naming
// where its size came from, and the sum of the capacities of each kind.
static CACHE_SIZE_SOURCE: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    let gauge = IntGaugeVec::new(
        Opts::new(
            "cache_size_source",
            "1 per cache and admission budget of /admin/cache-plan, labelled with where its size \
             came from: default, env:<variable>, config:<key> ([memory.caches] or a [server] \
             alias), collection:<key>, bounds:<key> for a { min, max } key the memory plan \
             sizes within, derived:<key>, constant, or plan:auto while [memory] mode = \"auto\" \
             gives it the memory plan's size. cache is the /metrics family, collection empty for a \
             process-wide one",
        ),
        &["cache", "collection", "source"],
    )
    .unwrap();
    per_collection(gauge)
});

// What each cache must hold for its collections' data, as their engines
// publish it (#1309), and that as a share of its size: one series per cache
// of the plan with a demand, labelled as `cache_size_source` is, so each
// demand is compared with its own cache, a process-wide one's summed over
// its collections.
static CACHE_DEMAND: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    let gauge = IntGaugeVec::new(
        Opts::new(
            "cache_demand_bytes",
            "What a cache of /admin/cache-plan must hold for its collections' data, as their \
             engines compute it: cache is the /metrics family, collection empty for a \
             process-wide one, whose demand sums its collections'. The PVOL pixel cache's is a \
             floor: requests need more",
        ),
        &["cache", "collection"],
    )
    .unwrap();
    per_collection(gauge)
});

// The least elastic memory leaves each cache (#1314): one series per cache
// with a keep floor, labelled as `cache_size_source` is.
static CACHE_KEEP: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    let gauge = IntGaugeVec::new(
        Opts::new(
            "cache_keep_bytes",
            "The keep floor of a cache of /admin/cache-plan: the least elastic memory leaves it \
             (#1314), the largest of 64 MiB for the meta-tile, rendered-image and vector-tile \
             caches, a demand cache's demand or a floor, and what its engines publish for a \
             first view (the newest frame's pre-warmed tiles, a forecast's default field), \
             smaller after a day without a lookup. cache is the /metrics family, collection \
             empty for a process-wide one, whose keep sums its collections'. No series for a \
             cache that keeps nothing",
        ),
        &["cache", "collection"],
    )
    .unwrap();
    per_collection(gauge)
});

static CACHE_DEMAND_RATIO: LazyLock<GaugeVec> = LazyLock::new(|| {
    let gauge = GaugeVec::new(
        Opts::new(
            "cache_demand_ratio",
            "cache_demand_bytes over the cache's capacity, the configured one or the memory \
             plan's in [memory] mode = \"auto\": above 1 the cache is below its demand and the \
             server has logged a WARN. No series for a disabled cache",
        ),
        &["cache", "collection"],
    )
    .unwrap();
    per_collection(gauge)
});

static MEMORY_CAPACITY_TOTAL: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    let gauge = IntGaugeVec::new(
        Opts::new(
            "memory_capacity_total_bytes",
            "Capacity of every cache (kind=cache) or admission budget (kind=budget) \
             of /admin/cache-plan, summed. Capacity, not memory: an unfilled cache holds less",
        ),
        &["kind"],
    )
    .unwrap();
    REGISTRY.register(Box::new(gauge.clone())).unwrap();
    gauge
});

static CACHE_GHOST_RING: LazyLock<IntGauge> = LazyLock::new(|| {
    int_gauge(
        "cache_ghost_ring_bytes",
        "Heap the caches' ghost rings hold, summed (#1314): the hashes of evicted keys a \
         cache remembers back over twice its capacity of evictions, about 35 to 70 bytes \
         each and at most 50 MiB a cache, outside every *_cache_bytes. Counted in the memory plan's heap as the stores \
         are; /admin/cache-plan has each cache's ghost_ring_bytes",
    )
});

/// Set the plan gauges from `rows`, dropping series of entries gone since
/// the last scrape.
fn update_cache_plan_gauges(rows: &[ds_cache::plan::Row]) {
    CACHE_SIZE_SOURCE.reset();
    CACHE_DEMAND.reset();
    CACHE_DEMAND_RATIO.reset();
    CACHE_KEEP.reset();
    for row in rows {
        let collection = row.entry.scope.collection().unwrap_or("");
        CACHE_SIZE_SOURCE
            .with_label_values(&[row.entry.id, collection, &row.source().to_string()])
            .set(1);
        let keep = crate::governor::keep_of(row);
        if row.entry.kind == ds_cache::plan::Kind::Cache && keep > 0 {
            CACHE_KEEP
                .with_label_values(&[row.entry.id, collection])
                .set(keep.min(i64::MAX as u64) as i64);
        }
        if let Some(demand) = &row.demand {
            let labels = [row.entry.id, collection];
            CACHE_DEMAND
                .with_label_values(&labels)
                .set(demand.bytes.min(i64::MAX as u64) as i64);
            let capacity = row.usage.capacity_bytes;
            if capacity > 0 {
                CACHE_DEMAND_RATIO
                    .with_label_values(&labels)
                    .set(demand.bytes as f64 / capacity as f64);
            }
        }
    }
    for kind in [ds_cache::plan::Kind::Cache, ds_cache::plan::Kind::Budget] {
        let total = crate::cache_plan::Totals::of(rows, kind);
        MEMORY_CAPACITY_TOTAL
            .with_label_values(&[kind.as_str()])
            .set(total.capacity_bytes.min(i64::MAX as u64) as i64);
        if kind == ds_cache::plan::Kind::Cache {
            CACHE_GHOST_RING.set(total.ghost_ring_bytes.min(i64::MAX as u64) as i64);
        }
    }
    crate::memory_plan::update_gauges();
}

static COLLECTIONS_HEALTHY: LazyLock<IntGauge> = LazyLock::new(|| {
    let gauge = IntGauge::new("collections_healthy", "Collections in ready state").unwrap();
    REGISTRY.register(Box::new(gauge.clone())).unwrap();
    gauge
});

static COLLECTIONS_DEGRADED: LazyLock<IntGauge> = LazyLock::new(|| {
    let gauge = IntGauge::new("collections_degraded", "Collections in degraded state").unwrap();
    REGISTRY.register(Box::new(gauge.clone())).unwrap();
    gauge
});

static COLLECTIONS_FAILED: LazyLock<IntGauge> = LazyLock::new(|| {
    let gauge = IntGauge::new("collections_failed", "Collections in failed state").unwrap();
    REGISTRY.register(Box::new(gauge.clone())).unwrap();
    gauge
});

static COLLECTIONS_LOADING: LazyLock<IntGauge> = LazyLock::new(|| {
    let gauge = IntGauge::new(
        "collections_loading",
        "Configured collections the startup load has not built yet (#317)",
    )
    .unwrap();
    REGISTRY.register(Box::new(gauge.clone())).unwrap();
    gauge
});

// Freshness per collection (#1007): `/health`'s `data_age_secs`, set each
// scrape by `refresh_data_age_gauge` from the same `collection_data_ages`.
static COLLECTION_DATA_AGE_SECONDS: LazyLock<IntGaugeVec> =
    LazyLock::new(|| collection_gauge("collection_data_age_seconds", DATA_AGE_HELP));
const DATA_AGE_HELP: &str =
    "Seconds since the newest data a collection serves (its /health data_age_secs)";

// Whether a collection whose engine reports a data age holds data (#1055):
// a series for each such collection, data or not, so an alert sees one that
// never loaded or whose data all aged out, which has no age series.
static COLLECTION_HAS_DATA: LazyLock<IntGaugeVec> =
    LazyLock::new(|| collection_gauge("collection_has_data", HAS_DATA_HELP));
const HAS_DATA_HELP: &str =
    "1 while a collection whose engine reports a data age holds data, 0 when it holds none";

// How often a collection's data arrives (#1375), what a staleness alert
// compares the data age with: measured on the timeline the age is, or the
// collection's `expected_interval`.
static COLLECTION_EXPECTED_INTERVAL_SECONDS: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    collection_gauge(
        "collection_expected_interval_seconds",
        EXPECTED_INTERVAL_HELP,
    )
});
const EXPECTED_INTERVAL_HELP: &str =
    "Seconds between a collection's timesteps, which its data age is measured on: the median \
     spacing of the newest timesteps or runs, or the collection's expected_interval. No series \
     below two timesteps without expected_interval";

/// The three data age families' series of the collections the freshness
/// alerts leave out (#193): radar sites, each series labelled
/// `alerting="false"`, so the rules' selectors can exclude them and the age,
/// interval and has-data series of one site still join. In the order of
/// [`refresh_data_age_gauge_locked`]'s families. Every other collection's
/// series keep the `collection` label alone.
static DATA_AGE_UNALERTED: LazyLock<[IntGaugeVec; 3]> = LazyLock::new(|| {
    let families = [
        unalerted_gauge("collection_data_age_seconds", DATA_AGE_HELP),
        unalerted_gauge("collection_has_data", HAS_DATA_HELP),
        unalerted_gauge(
            "collection_expected_interval_seconds",
            EXPECTED_INTERVAL_HELP,
        ),
    ];
    REGISTRY
        .register(Box::new(UnalertedDataAge(families.clone())))
        .unwrap();
    families
});

/// A gauge family `name` labelled `collection` and `alerting`, left
/// unregistered: [`UnalertedDataAge`] gathers it.
fn unalerted_gauge(name: &str, help: &str) -> IntGaugeVec {
    IntGaugeVec::new(Opts::new(name, help), &["collection", "alerting"]).unwrap()
}

/// Gathers [`DATA_AGE_UNALERTED`] into the registered data age families of
/// the same names, which the registry merges by name. It describes nothing,
/// an unchecked collector: the registry refuses a second family of one name
/// with other labels, and a label on every series would change the series of
/// the collections the alerts watch. The help strings match, as the merged
/// family keeps one of them.
struct UnalertedDataAge([IntGaugeVec; 3]);

impl Collector for UnalertedDataAge {
    fn desc(&self) -> Vec<&prometheus::core::Desc> {
        Vec::new()
    }

    fn collect(&self) -> Vec<prometheus::proto::MetricFamily> {
        self.0.iter().flat_map(Collector::collect).collect()
    }
}

// How late a collection's data arrives (#1389), which a staleness alert adds
// to its threshold: the median, over the newest observed arrivals, of when
// the server first served a timestep minus its timestamp
// (`crate::delivery_delay`).
static COLLECTION_EXPECTED_DELAY_SECONDS: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    collection_gauge(
        "collection_expected_delay_seconds",
        "Seconds between a timestep's timestamp and when the server first served it, on the \
         timeline the data age is measured on: the median over the newest arrivals the server \
         observed. Negative for data that arrives ahead of its timestamp. No series until a \
         timestep arrives after boot",
    )
});

static HTTP_RESPONSE_BYTES: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let counter = IntCounterVec::new(
        Opts::new(
            "http_response_bytes_total",
            "Total HTTP response body bytes sent",
        ),
        &["method", "path", "api"],
    )
    .unwrap();
    REGISTRY.register(Box::new(counter.clone())).unwrap();
    counter
});

// GeoTIFF tile cache (per collection): compressed bytes of remote COGs.
static TILE_CACHE_METRICS: LazyLock<CollectionCacheMetricSet> = LazyLock::new(|| {
    CollectionCacheMetricSet::new("tile_cache", "GeoTIFF tile cache", true, false)
});

// GeoTIFF decoded-chunk cache (#463) — process-global, byte-bounded LRU of
// decoded (native) source tiles for LOCAL files, so the ~50–190 meta-tile
// renders tiling one viewport don't re-decompress the same source tile ~6×
// per frame.
// Satellite scan and decoded-strip caches (#819) — process-global,
// byte-bounded: whole compressed scans held for rendering, and the 24-row
// strips renders decode from them.
static SATELLITE_FRAME_CACHE_METRICS: LazyLock<CacheMetricSet> = LazyLock::new(|| {
    CacheMetricSet::new(
        "satellite_frame_cache",
        "Satellite scan cache",
        None,
        Some("scan downloads"),
        false,
    )
});

// Whether each satellite collection's time window is held in the scan cache:
// the poll keeps it resident while every window fits
// MC_SATELLITE_FRAME_CACHE_MB, so resident below window means requests
// download scans. Set per scrape from the live engines, reset first so a
// removed collection's series goes too.
fn collection_gauge(name: &str, help: &str) -> IntGaugeVec {
    per_collection(IntGaugeVec::new(Opts::new(name, help), &["collection"]).unwrap())
}

static SATELLITE_FRAME_WINDOW_BYTES: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    collection_gauge(
        "satellite_frame_window_bytes",
        "Bytes of the scans in a satellite collection's time window",
    )
});

static SATELLITE_FRAME_WINDOW_RESIDENT_BYTES: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    collection_gauge(
        "satellite_frame_window_resident_bytes",
        "Bytes of the scans in a satellite collection's time window held in the scan cache",
    )
});

static SATELLITE_FRAME_REINGESTS: LazyLock<DeltaCounter> = LazyLock::new(|| {
    DeltaCounter::new(
        "satellite_frame_reingests_total",
        "Satellite scans downloaded again by a poll after the scan cache evicted them",
    )
});

static SATELLITE_STRIP_CACHE_METRICS: LazyLock<CacheMetricSet> = LazyLock::new(|| {
    CacheMetricSet::new(
        "satellite_strip_cache",
        "Satellite decoded-strip cache",
        None,
        Some("strip decodes"),
        false,
    )
});

static GEOTIFF_DECODED_CHUNK_CACHE_METRICS: LazyLock<CacheMetricSet> = LazyLock::new(|| {
    CacheMetricSet::new(
        "geotiff_decoded_chunk_cache",
        "GeoTIFF decoded-chunk cache",
        Some("local and remote sources"),
        Some("tile decompressions"),
        false,
    )
});

static GEOTIFF_DECODE_USED: LazyLock<IntGauge> = LazyLock::new(|| {
    int_gauge(
        "geotiff_decode_reserved_bytes",
        "Reserved transient GeoTIFF decode memory",
    )
});
static GEOTIFF_DECODE_PEAK: LazyLock<IntGauge> = LazyLock::new(|| {
    int_gauge(
        "geotiff_decode_reserved_peak_bytes",
        "Most transient GeoTIFF decode memory reserved at once since the previous scrape",
    )
});
static GEOTIFF_DECODE_LIMIT: LazyLock<IntGauge> = LazyLock::new(|| {
    int_gauge(
        "geotiff_decode_capacity_bytes",
        "Transient GeoTIFF decode memory capacity",
    )
});
static GEOTIFF_DECODE_REJECTED: LazyLock<DeltaCounter> = LazyLock::new(|| {
    DeltaCounter::new(
        "geotiff_decode_rejected_total",
        "GeoTIFF decodes rejected by memory admission",
    )
});

// NetCDF decoded-field cache and field-read admission (#1067), process-global
// like the GeoTIFF ones.
static NETCDF_FIELD_CACHE_METRICS: LazyLock<CacheMetricSet> = LazyLock::new(|| {
    CacheMetricSet::new(
        "netcdf_field_cache",
        "NetCDF decoded-field cache",
        None,
        Some("field reads"),
        false,
    )
});
// The open file handles of each NetCDF catalog (#1307): what the readers
// parsed, held for as long as a file is catalogued.
static NETCDF_OPEN_FILE_BYTES: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    collection_gauge(
        "netcdf_open_file_bytes",
        "Estimated heap bytes of a NetCDF collection's open file handles: their parsed \
         metadata",
    )
});
static NETCDF_READ_USED: LazyLock<IntGauge> = LazyLock::new(|| {
    int_gauge(
        "netcdf_read_reserved_bytes",
        "Reserved transient NetCDF field-read memory",
    )
});
static NETCDF_READ_PEAK: LazyLock<IntGauge> = LazyLock::new(|| {
    int_gauge(
        "netcdf_read_reserved_peak_bytes",
        "Most transient NetCDF field-read memory reserved at once since the previous scrape",
    )
});
static NETCDF_READ_LIMIT: LazyLock<IntGauge> = LazyLock::new(|| {
    int_gauge(
        "netcdf_read_capacity_bytes",
        "Transient NetCDF field-read memory capacity",
    )
});
static NETCDF_READ_REJECTED: LazyLock<DeltaCounter> = LazyLock::new(|| {
    DeltaCounter::new(
        "netcdf_read_rejected_total",
        "NetCDF field reads rejected by memory admission",
    )
});
// Remote NetCDF files read by HTTP range (#1067 PR 5): the metadata-block and
// compressed-chunk caches under the reader, the field fills detached from
// the requests that started them, and the per-host request limit.
static NETCDF_BLOCK_CACHE_METRICS: LazyLock<CacheMetricSet> = LazyLock::new(|| {
    CacheMetricSet::new(
        "netcdf_block_cache",
        "NetCDF remote metadata-block cache",
        None,
        Some("block GETs"),
        false,
    )
});
static NETCDF_CHUNK_CACHE_METRICS: LazyLock<CacheMetricSet> = LazyLock::new(|| {
    CacheMetricSet::new(
        "netcdf_chunk_cache",
        "NetCDF remote compressed-chunk cache",
        None,
        Some("chunk GETs"),
        false,
    )
});
static NETCDF_DETACHED_PENDING: LazyLock<IntGauge> = LazyLock::new(|| {
    int_gauge(
        "netcdf_detached_fills_pending",
        "Remote NetCDF field fills running detached from the request that started them",
    )
});
static NETCDF_DETACHED_TOTAL: LazyLock<DeltaCounter> = LazyLock::new(|| {
    DeltaCounter::new(
        "netcdf_detached_fills_total",
        "Remote NetCDF field fills detached from their request",
    )
});
static NETCDF_DETACHED_INLINE: LazyLock<DeltaCounter> = LazyLock::new(|| {
    DeltaCounter::new(
        "netcdf_detached_fills_inline_total",
        "Remote NetCDF field fills run inline because the detached ones were at their cap",
    )
});
// One series per configured remote host: a bounded label set.
fn host_gauge(name: &str, help: &str) -> IntGaugeVec {
    let gauge = IntGaugeVec::new(Opts::new(name, help), &["host"]).unwrap();
    REGISTRY.register(Box::new(gauge.clone())).unwrap();
    gauge
}
static STORAGE_HOST_REQUESTS_IN_FLIGHT: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    host_gauge(
        "storage_host_requests_in_flight",
        "Requests holding one of a remote host's or S3 bucket's request permits",
    )
});
static STORAGE_HOST_REQUESTS_QUEUED: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    host_gauge(
        "storage_host_requests_queued",
        "Requests waiting for one of a remote host's or S3 bucket's request permits",
    )
});
static STORAGE_HOST_REQUEST_LIMIT: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    host_gauge(
        "storage_host_request_limit",
        "Requests a remote host or S3 bucket allows in flight at once now: the configured \
         limit, or less while it backs off from a 429 or an S3 503 SlowDown",
    )
});
static STORAGE_HOST_THROTTLED_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let counter = IntCounterVec::new(
        Opts::new(
            "storage_host_throttled_total",
            "Throttling answers from a remote host or S3 bucket, to every store on it: 429 \
             Too Many Requests (#1290), an S3 bucket's 503 SlowDown (#1530)",
        ),
        &["host"],
    )
    .unwrap();
    REGISTRY.register(Box::new(counter.clone())).unwrap();
    counter
});
// One series per collection, host and status that has had one: the
// configured collections, the hosts their stores read and a few statuses.
static STORAGE_RETRYABLE_RESPONSES: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let counter = IntCounterVec::new(
        Opts::new(
            "storage_retryable_responses_total",
            "Answers object_store retries (5xx, 429, 408) from a remote store's host, one \
             per attempt, by the collection whose request it answered (#1336)",
        ),
        &["collection", "host", "status"],
    )
    .unwrap();
    per_collection(counter)
});
// One series per collection, store and ceiling, of two, that has had one.
static STORAGE_LISTINGS_REFUSED: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let counter = IntCounterVec::new(
        Opts::new(
            "storage_listings_refused_total",
            "Remote listings refused for being over a ceiling, by which: its entries or its \
             reply's bytes (#1613). The collection keeps what it serves from the prefix",
        ),
        &["collection", "store", "limit"],
    )
    .unwrap();
    per_collection(counter)
});
// One series per collection, pair of sources and reason, of two, that has
// had one.
static STORAGE_FAILOVERS: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let counter = IntCounterVec::new(
        Opts::new(
            "storage_failovers_total",
            "Storage operations a collection's fallback source served, its first source \
             being throttled or unreachable, by reason (#1560)",
        ),
        &["collection", "store", "fallback", "reason"],
    )
    .unwrap();
    per_collection(counter)
});

// Lightning strike-window cache (#504) — process-global, byte-bounded LRU of
// decoded event windows for the events-shape map layer, so the ~50-190
// meta-tile renders tiling one frame share ONE DB fetch.
static LIGHTNING_STRIKE_CACHE_METRICS: LazyLock<CacheMetricSet> = LazyLock::new(|| {
    CacheMetricSet::new(
        "lightning_strike_cache",
        "Lightning strike-window cache",
        Some("events map layers"),
        Some("window DB fetches"),
        false,
    )
});

// Station-frame cache (#1063, #1204) — process-global, byte-bounded LRU of
// the station map layers' frames (`ds_render::station_symbols`), shared by
// the CSV, BUFR and PostGIS station engines, so the meta-tiles of one frame
// share ONE frame read (a DB statement for PostGIS).
static STATION_FRAME_CACHE_METRICS: LazyLock<CacheMetricSet> = LazyLock::new(|| {
    CacheMetricSet::new(
        "station_frame_cache",
        "Station map frame cache",
        Some("station map layers"),
        Some("frame reads: a DB statement for PostGIS, the in-memory store for CSV and BUFR"),
        false,
    )
});

// PostGIS engine gauges (#110). All set per-scrape from live engine state — no
// delta-tracking needed (they're true gauges, not cumulative counters; the
// per-query duration/rows/error histograms are a follow-up — see the metrics
// block in metrics_handler).
fn pg_int_gauge(name: &str, help: &str, labels: &[&str]) -> IntGaugeVec {
    labelled(
        IntGaugeVec::new(Opts::new(name, help), labels).unwrap(),
        labels,
    )
}
fn pg_int_counter(name: &str, help: &str, labels: &[&str]) -> IntCounterVec {
    labelled(
        IntCounterVec::new(Opts::new(name, help), labels).unwrap(),
        labels,
    )
}
/// Register `family`, [`per_collection`] when `labels` has `collection`.
fn labelled<T: MetricVecBuilder + 'static>(family: MetricVec<T>, labels: &[&str]) -> MetricVec<T> {
    if labels.contains(&"collection") {
        return per_collection(family);
    }
    REGISTRY.register(Box::new(family.clone())).unwrap();
    family
}
static POSTGIS_UP: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    pg_int_gauge(
        "postgis_up",
        "1 if the PostGIS collection's DB is reachable (latest 30s SELECT 1 ping), else 0",
        &["collection"],
    )
});
static POSTGIS_LOCATIONS_TRUNCATED: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    pg_int_gauge(
        "postgis_locations_truncated",
        "1 if [postgis] max_locations cut the PostGIS collection's cached station list, or in \
         mode B the station registry it is enriched from (/health degraded), else 0",
        &["collection"],
    )
});
static POSTGIS_POOL_SIZE: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    pg_int_gauge(
        "postgis_pool_size",
        "Currently open/managed connections in the PostGIS pool",
        &["pool_key"],
    )
});
static POSTGIS_POOL_MAX_SIZE: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    pg_int_gauge(
        "postgis_pool_max_size",
        "Configured PostGIS pool capacity (max connections)",
        &["pool_key"],
    )
});
static POSTGIS_POOL_AVAILABLE: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    pg_int_gauge(
        "postgis_pool_available",
        "Connections acquirable now without waiting (open-idle + unallocated slots up to max)",
        &["pool_key"],
    )
});
static POSTGIS_POOL_WAITING: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    pg_int_gauge(
        "postgis_pool_waiting",
        "Tasks waiting for a PostGIS connection",
        &["pool_key"],
    )
});
// Cumulative counts → real Prometheus counters (monotonic across reloads via the
// rebaseline-on-reset delta-tracking in metrics_handler), so `rate()`/`increase()`
// behave; a gauge would saw-tooth to 0 on reload and clamp the rate to 0.
static POSTGIS_METADATA_REFRESHES_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    pg_int_counter(
        "postgis_metadata_refreshes_total",
        "Total metadata refreshes",
        &["collection"],
    )
});
static POSTGIS_METADATA_REFRESH_FAILURES_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    pg_int_counter(
        "postgis_metadata_refresh_failures_total",
        "Total failed metadata refreshes",
        &["collection"],
    )
});
static POSTGIS_PINGS_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    pg_int_counter(
        "postgis_pings_total",
        "Total SELECT 1 health pings (failure ratio = failures_total / pings_total)",
        &["collection"],
    )
});
static POSTGIS_PING_FAILURES_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    pg_int_counter(
        "postgis_ping_failures_total",
        "Total failed SELECT 1 health pings",
        &["collection"],
    )
});
// WIS2 ingest (ds-wis2 pipeline) — one series set per collection with a
// `[….wis2]` source (CAP, BUFR, GRIB). Counters follow the
// postgis delta scheme: engines are replaced on reload, detected as a backward
// step and rebaselined (see `delta_counts`).
static WIS2_BROKER_CONNECTED: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    pg_int_gauge(
        "wis2_broker_connected",
        "1 while the WIS2 Global Broker session is connected and subscribed, else 0",
        &["collection"],
    )
});
static WIS2_LAST_MESSAGE_AGE_SECONDS: LazyLock<GaugeVec> = LazyLock::new(|| {
    let gauge = GaugeVec::new(
        Opts::new(
            "wis2_last_message_age_seconds",
            "Seconds since the last accepted WIS2 notification (absent until the first)",
        ),
        &["collection"],
    )
    .unwrap();
    per_collection(gauge)
});
static WIS2_NOTIFICATION_LAG_SECONDS: LazyLock<GaugeVec> = LazyLock::new(|| {
    let gauge = GaugeVec::new(
        Opts::new(
            "wis2_notification_lag_seconds",
            "Receipt time minus pubtime of the last accepted WIS2 notification",
        ),
        &["collection"],
    )
    .unwrap();
    per_collection(gauge)
});
static WIS2_MESSAGES_RECEIVED_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    pg_int_counter(
        "wis2_messages_received_total",
        "WIS2 notifications received from the broker (before dedup)",
        &["collection"],
    )
});
static WIS2_MESSAGES_DROPPED_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    pg_int_counter(
        "wis2_messages_dropped_total",
        "WIS2 notifications dropped before reaching the engine, by reason \
         (parse, duplicate, policy, integrity, size, download, decode, pubtime, topic)",
        &["collection", "reason"],
    )
});
static WIS2_RECONNECTS_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    pg_int_counter(
        "wis2_reconnects_total",
        "WIS2 broker connections lost (each is followed by a backoff reconnect)",
        &["collection"],
    )
});
static WIS2_DOWNLOADS_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    pg_int_counter(
        "wis2_downloads_total",
        "HTTP downloads of WIS2 data objects / auxiliary links attempted",
        &["collection"],
    )
});
static WIS2_DOWNLOAD_FAILURES_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    pg_int_counter(
        "wis2_download_failures_total",
        "WIS2 downloads that failed (network, non-2xx, over the size cap)",
        &["collection"],
    )
});
static WIS2_INTEGRITY_UNVERIFIED_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    pg_int_counter(
        "wis2_integrity_unverified_total",
        "WIS2 payloads accepted with an integrity method this build cannot check (sha3-*)",
        &["collection"],
    )
});
// The duplicate filter of each WIS2 subscription (#1307): PT1H by default,
// at most 200000 data_ids.
static WIS2_DEDUP_ENTRIES: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    collection_gauge(
        "wis2_dedup_entries",
        "WIS2 data_ids the duplicate filter remembers (cap 200000)",
    )
});
static WIS2_DEDUP_BYTES: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    collection_gauge(
        "wis2_dedup_bytes",
        "Estimated heap bytes of the WIS2 duplicate filter: data_ids and message ids",
    )
});
// CAP engine (every source mode).
static CAP_ALERTS_ACTIVE: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    pg_int_gauge(
        "cap_alerts_active",
        "Alert areas in the current CAP catalog (after supersede resolution)",
        &["collection"],
    )
});
static CAP_ALERTS_HELD: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    pg_int_gauge(
        "cap_alerts_held",
        "Alerts held in the WIS2 accumulator (WIS2 mode only)",
        &["collection"],
    )
});
// Memory the CAP engine holds outside every cache (#1307).
static CAP_ALERT_BYTES: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    pg_int_gauge(
        "cap_alert_bytes",
        "Estimated heap bytes a CAP collection holds, by part: accumulator = the WIS2 alerts \
         held with their hints and tombstones, catalog = the published alert areas and \
         features, geocode = the geocode_geometry zone lookup",
        &["collection", "part"],
    )
});
static CAP_ALERTS_SUPERSEDED_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    pg_int_counter(
        "cap_alerts_superseded_total",
        "Alerts withdrawn by a CAP Update/Cancel reference chain",
        &["collection"],
    )
});
static CAP_WIS2_DOCUMENTS_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    pg_int_counter(
        "cap_wis2_documents_total",
        "CAP documents received over WIS2, by result (ingested, rejected, deleted)",
        &["collection", "result"],
    )
});
static CAP_WIS2_GEOMETRY_HINTS_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    pg_int_counter(
        "cap_wis2_geometry_hints_total",
        "rel=geometry hints from WIS2 notifications, by result (attached, rejected)",
        &["collection", "result"],
    )
});
static CAP_WIS2_EVICTED_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    pg_int_counter(
        "cap_wis2_evicted_total",
        "Alerts evicted from the WIS2 accumulator (expired + grace, or over max_alerts)",
        &["collection"],
    )
});
static CAP_WIS2_EVICTED_VALID_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    pg_int_counter(
        "cap_wis2_evicted_valid_total",
        "Still-valid alerts evicted from the WIS2 accumulator by the max_alerts cap (#805)",
        &["collection"],
    )
});

// BUFR observation engine.
static BUFR_STATIONS: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    pg_int_gauge(
        "bufr_stations",
        "Stations held in the BUFR observation store",
        &["collection"],
    )
});
static BUFR_REPORTS_STORED: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    pg_int_gauge(
        "bufr_reports_stored",
        "Station reports (rows) held in the BUFR observation store",
        &["collection"],
    )
});
// Memory the BUFR store holds outside every cache (#1307), estimated when
// the store's metadata snapshot is rebuilt.
static BUFR_STORE_BYTES: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    collection_gauge(
        "bufr_store_bytes",
        "Estimated heap bytes of the BUFR observation store: stations and report rows",
    )
});
static BUFR_SNAPSHOT_BYTES: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    collection_gauge(
        "bufr_snapshot_bytes",
        "Estimated heap bytes of the BUFR store's metadata snapshot: stations, locations, \
         features",
    )
});
static BUFR_DELETION_INDEX_ENTRIES: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    collection_gauge(
        "bufr_deletion_index_entries",
        "WIS2 data_ids the BUFR deletion index remembers, the rows each produced (cap 200000)",
    )
});
static BUFR_DELETION_INDEX_BYTES: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    collection_gauge(
        "bufr_deletion_index_bytes",
        "Estimated heap bytes of the BUFR WIS2 deletion index",
    )
});
static BUFR_SCANS_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    pg_int_counter(
        "bufr_scans_total",
        "Source scans (data_path mode), by result (ok, failed)",
        &["collection", "result"],
    )
});
static BUFR_FILES_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    pg_int_counter(
        "bufr_files_total",
        "BUFR files / payloads fetched for decoding",
        &["collection"],
    )
});
static BUFR_REPORTS_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    pg_int_counter(
        "bufr_reports_total",
        "Decoded station reports, by result (ingested, replaced, out_of_window, skipped), and \
         NIL bulletins, a centre's word that it has no report to send (nil)",
        &["collection", "result"],
    )
});
static BUFR_DECODE_FAILURES_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    pg_int_counter(
        "bufr_decode_failures_total",
        "BUFR messages that could not be decoded, by reason (error, unsupported) and kind \
         (not_bufr, truncated, unknown_descriptor, invalid, unsupported)",
        &["collection", "reason", "kind"],
    )
});

/// WIS2 drop reasons, each its own counter.
const WIS2_DROPS: usize = ds_wis2::DropReason::ALL.len();
/// The `wis2_*` counters kept per collection: received, the drop reasons,
/// reconnects, downloads, download failures, integrity unverified.
const WIS2_COUNTERS: usize = WIS2_DROPS + 5;

/// Emit the `wis2_*` series for one collection from a pipeline snapshot.
fn scrape_wis2_status(
    last: &mut HashMap<String, [u64; WIS2_COUNTERS]>,
    cid: &str,
    snap: &ds_wis2::StatusSnapshot,
) {
    WIS2_BROKER_CONNECTED
        .with_label_values(&[cid])
        .set((snap.connected && snap.subscribed) as i64);
    WIS2_DEDUP_ENTRIES
        .with_label_values(&[cid])
        .set(snap.dedup_entries.min(i64::MAX as u64) as i64);
    WIS2_DEDUP_BYTES
        .with_label_values(&[cid])
        .set(snap.dedup_bytes.min(i64::MAX as u64) as i64);
    if let Some(age) = snap.last_message_age_secs {
        WIS2_LAST_MESSAGE_AGE_SECONDS
            .with_label_values(&[cid])
            .set(age as f64);
    }
    if let Some(lag) = snap.last_lag_secs {
        WIS2_NOTIFICATION_LAG_SECONDS
            .with_label_values(&[cid])
            .set(lag as f64);
    }
    const AFTER: usize = 1 + WIS2_DROPS;
    let mut cur = [0u64; WIS2_COUNTERS];
    cur[0] = snap.messages_received_total;
    cur[1..AFTER].copy_from_slice(&snap.dropped_total);
    cur[AFTER] = snap.reconnects_total;
    cur[AFTER + 1] = snap.downloads_total;
    cur[AFTER + 2] = snap.download_failures_total;
    cur[AFTER + 3] = snap.integrity_unverified_total;
    let d = delta_counts(last, cid, cur);
    WIS2_MESSAGES_RECEIVED_TOTAL
        .with_label_values(&[cid])
        .inc_by(d[0]);
    for (i, reason) in ds_wis2::DropReason::ALL.iter().enumerate() {
        WIS2_MESSAGES_DROPPED_TOTAL
            .with_label_values(&[cid, reason.label()])
            .inc_by(d[1 + i]);
    }
    WIS2_RECONNECTS_TOTAL
        .with_label_values(&[cid])
        .inc_by(d[AFTER]);
    WIS2_DOWNLOADS_TOTAL
        .with_label_values(&[cid])
        .inc_by(d[AFTER + 1]);
    WIS2_DOWNLOAD_FAILURES_TOTAL
        .with_label_values(&[cid])
        .inc_by(d[AFTER + 2]);
    WIS2_INTEGRITY_UNVERIFIED_TOTAL
        .with_label_values(&[cid])
        .inc_by(d[AFTER + 3]);
}

/// Increments to apply for a fixed set of per-collection counters read from
/// an engine that may have been replaced (and reset to zero) by a reload:
/// a backward step on any counter rebaselines all of them so the delta is
/// never negative.
fn delta_counts<const N: usize>(
    last: &mut HashMap<String, [u64; N]>,
    key: &str,
    cur: [u64; N],
) -> [u64; N] {
    let prev = last.get(key).copied().unwrap_or([0; N]);
    let base = if cur.iter().zip(prev.iter()).any(|(c, p)| c < p) {
        [0; N]
    } else {
        prev
    };
    last.insert(key.to_string(), cur);
    let mut out = [0; N];
    for i in 0..N {
        out[i] = cur[i] - base[i];
    }
    out
}

static POSTGIS_METADATA_REFRESH_SECONDS: LazyLock<GaugeVec> = LazyLock::new(|| {
    let gauge = GaugeVec::new(
        Opts::new(
            "postgis_metadata_refresh_seconds",
            "Duration of the most recent PostGIS metadata refresh, seconds",
        ),
        &["collection"],
    )
    .unwrap();
    per_collection(gauge)
});

// Rendered image cache (global — shared across all collections that render).
static RENDERED_CACHE_METRICS: LazyLock<CacheMetricSet> = LazyLock::new(|| {
    CacheMetricSet::new("rendered_cache", "rendered image cache", None, None, true)
});

// PVOL lazy pixel cache (#289 / PR #290) — global byte-bounded LRU of decoded
// radar moment arrays, shared across every per-site PVOL collection. The
// failures counter surfaces the otherwise-silent degradation when a moment's
// pixels can't be read/decoded at render time (was a hard catalog rejection
// before lazy loading).
static PVOL_PIXEL_CACHE_METRICS: LazyLock<CacheMetricSet> =
    LazyLock::new(|| CacheMetricSet::new("pvol_pixel_cache", "PVOL pixel cache", None, None, true));

static PVOL_PIXEL_CACHE_INSERTS: LazyLock<DeltaCounter> = LazyLock::new(|| {
    DeltaCounter::new(
        "pvol_pixel_cache_inserts_total",
        "PVOL pixel cache inserts (request-time decodes + poll-time pre-warm). \
         Sustained inserts while entries/bytes sit at capacity = LRU eviction \
         churn: the pre-warmed working set exceeds [memory.caches] pvol_pixel (#476)",
    )
});

static PVOL_PIXEL_READ_FAILURES: LazyLock<DeltaCounter> = LazyLock::new(|| {
    DeltaCounter::new(
        "pvol_pixel_read_failures_total",
        "PVOL lazy pixel reads that found no usable data (missing file, decode failure) and degraded to nodata; reads that fail the request instead are pvol_pixel_read_aborts_total",
    )
});

/// By `reason` (#1046): the PVOL pixel reads that failed their request
/// rather than reading as nodata, which `pvol_pixel_read_failures_total`
/// does not count (#993).
static PVOL_PIXEL_READ_ABORTS: LazyLock<[DeltaCounter; 2]> = LazyLock::new(|| {
    engine_odim::AbortReason::ALL.map(|reason| {
        DeltaCounter::labelled(
            "pvol_pixel_read_aborts_total",
            "PVOL lazy pixel reads that failed their request (503, EDR 504) instead of reading \
             as nodata. reason: deadline = the request deadline passed during the read or \
             while waiting for another request's load of the file, storage = a failure a retry \
             can heal or a refusal (401/403, a local file this process may not read)",
            "reason",
            reason.as_str(),
        )
    })
});

// PVOL EDR read admission (#1041): the bytes an EDR walk's volume batches
// fetch and decode, process-global like the GeoTIFF/Zarr budgets.
// The PVOL catalog of each odim-volume source (#1307): parsed volume
// metadata and what its scans remember of the volumes left out (#1398), no
// pixels.
static PVOL_CATALOG_BYTES: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    collection_gauge(
        "pvol_catalog_bytes",
        "Estimated heap bytes of a PVOL source's catalog: the parsed metadata of its volumes \
         and sites, and what its scans remember of the volumes they leave out",
    )
});
// What each odim-volume source's scans do (#193): the construction scan and
// every poll, by the source's (base) collection id.
static PVOL_SCANS: LazyLock<IntCounterVec> = LazyLock::new(|| {
    pg_int_counter(
        "pvol_scans_total",
        "PVOL source scans, the construction scan included, by result: ok, or failed (the \
         source could not be listed; the previous catalog is kept)",
        &["collection", "result"],
    )
});
static PVOL_LAST_SCAN_SECONDS: LazyLock<GaugeVec> = LazyLock::new(|| {
    per_collection(
        GaugeVec::new(
            Opts::new(
                "pvol_last_scan_duration_seconds",
                "Duration of a PVOL source's most recent scan, failed or not: listing, \
                 downloads, parses and the pixel pre-warm",
            ),
            &["collection"],
        )
        .unwrap(),
    )
});
static PVOL_SCAN_VOLUMES: LazyLock<IntCounterVec> = LazyLock::new(|| {
    pg_int_counter(
        "pvol_scan_volumes_total",
        "Volumes PVOL scans went through, by outcome: cached (taken from the parse cache, \
         nothing read), parsed (read and parsed), read_failed, parse_failed. All but cached \
         are parse-cache misses; a failed volume is read again by the next scan",
        &["collection", "outcome"],
    )
});
static PVOL_CATALOG_VOLUMES: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    collection_gauge(
        "pvol_catalog_volumes",
        "Volumes a PVOL source's catalog holds, every one in its parse cache",
    )
});
static PVOL_CATALOG_SITES: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    collection_gauge(
        "pvol_catalog_sites",
        "Radar sites a PVOL source's catalog holds",
    )
});
static PVOL_SITES_OVER_CAP: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    collection_gauge(
        "pvol_sites_over_cap",
        "Radar sites the last good scan of a PVOL source left out, past its max_sites",
    )
});
static PVOL_READ_USED: LazyLock<IntGauge> = LazyLock::new(|| {
    int_gauge(
        "pvol_read_reserved_bytes",
        "Reserved PVOL EDR read memory: volume bytes fetched and moments decoded, \
         and ODIM composite EDR reads beside a query's first",
    )
});
static PVOL_READ_PEAK: LazyLock<IntGauge> = LazyLock::new(|| {
    int_gauge(
        "pvol_read_reserved_peak_bytes",
        "Most PVOL and ODIM composite EDR read memory reserved at once since the previous scrape",
    )
});
static PVOL_READ_LIMIT: LazyLock<IntGauge> =
    LazyLock::new(|| int_gauge("pvol_read_capacity_bytes", "PVOL EDR read memory capacity"));
static PVOL_READ_REJECTED: LazyLock<DeltaCounter> = LazyLock::new(|| {
    DeltaCounter::new(
        "pvol_read_rejected_total",
        "PVOL EDR reads rejected by memory admission",
    )
});
static SATELLITE_READ_USED: LazyLock<IntGauge> = LazyLock::new(|| {
    int_gauge(
        "satellite_read_reserved_bytes",
        "Reserved satellite scan read memory: scans being downloaded and decoded",
    )
});
static SATELLITE_READ_PEAK: LazyLock<IntGauge> = LazyLock::new(|| {
    int_gauge(
        "satellite_read_reserved_peak_bytes",
        "Most satellite scan read memory reserved at once since the previous scrape",
    )
});
static SATELLITE_READ_LIMIT: LazyLock<IntGauge> = LazyLock::new(|| {
    int_gauge(
        "satellite_read_capacity_bytes",
        "Satellite scan read memory capacity",
    )
});
static SATELLITE_READ_REJECTED: LazyLock<DeltaCounter> = LazyLock::new(|| {
    DeltaCounter::new(
        "satellite_read_rejected_total",
        "Downloads of evicted satellite scans rejected by memory admission",
    )
});

// 3D Tiles encoded-content cache — global, the final `.pnts`/`.glb` bytes per
// (collection, product, quantity, time, params, data-version), so repeats and
// `If-None-Match` revalidations skip the engine read + encode entirely.
static TILES3D_CONTENT_CACHE_METRICS: LazyLock<CacheMetricSet> = LazyLock::new(|| {
    CacheMetricSet::new(
        "tiles3d_content_cache",
        "3D Tiles encoded-content cache",
        None,
        Some("full engine read + encode"),
        false,
    )
});

// PVOL resampled voxel-grid cache — global, the cylindrical grids the 3D Tiles
// mesh products (isosurface / echo-top / voxels) share per (volume, quantity,
// dims) instead of repeating the multi-million-cell polar resample.
static PVOL_VOXEL_GRID_CACHE_METRICS: LazyLock<CacheMetricSet> = LazyLock::new(|| {
    CacheMetricSet::new(
        "pvol_voxel_grid_cache",
        "PVOL voxel-grid cache",
        None,
        Some("full polar resamples"),
        false,
    )
});

// COMP composite cache (#212) — process-global, byte-bounded LRU of decoded
// ODIM composites, so a concurrent full-viewport WMS animation keeps every
// active timestep resident instead of ping-ponging a single slot and
// re-decoding the same (up to 134 MB OPERA) grid many times.
static ODIM_COMPOSITE_CACHE_METRICS: LazyLock<CacheMetricSet> = LazyLock::new(|| {
    CacheMetricSet::new(
        "odim_composite_cache",
        "ODIM COMP composite cache",
        None,
        Some("full HDF5 decodes"),
        false,
    )
});

// Storm-cell segmentation memo (#367) — per-volume `CellSet`s, so an
// animation window / repeated tracking request re-segments only the newest
// volume.
static PVOL_CELL_SET_CACHE_METRICS: LazyLock<CacheMetricSet> = LazyLock::new(|| {
    CacheMetricSet::new(
        "pvol_cell_set_cache",
        "PVOL storm-cell set cache",
        None,
        Some("full segmentations"),
        false,
    )
});

// Meta-tile pixel cache (#202) — global, decoded-RGBA tiles for the Web
// Mercator WMS meta-tiling path. Distinct from the per-collection GeoTIFF
// compressed-byte tile cache (`tile_cache_*`).
static METATILE_CACHE_METRICS: LazyLock<CacheMetricSet> = LazyLock::new(|| {
    CacheMetricSet::new("metatile_cache", "meta-tile pixel cache", None, None, true)
});

// MVT tile cache (#1307): process-wide, encoded vector tiles of every
// Tiles collection, 128 MiB.
static VECTOR_TILE_CACHE_METRICS: LazyLock<CacheMetricSet> = LazyLock::new(|| {
    CacheMetricSet::new(
        "vector_tile_cache",
        "MVT tile cache",
        None,
        Some("tile encodes"),
        true,
    )
});

// Solid-image memo (#1307): the encoded all-nodata images and WMS error
// tiles, 32 MiB.
static SOLID_IMAGE_CACHE_METRICS: LazyLock<CacheMetricSet> = LazyLock::new(|| {
    CacheMetricSet::new(
        "solid_image_cache",
        "solid-image memo",
        None,
        Some("image encodes"),
        true,
    )
});

static METATILE_DECLINES: LazyLock<DeltaCounter> = LazyLock::new(|| {
    DeltaCounter::new(
        "metatile_declines_total",
        "WMS renders where meta-tiling declined because the covering tile \
         count exceeded the pixel-proportional budget, falling back to an \
         uncached direct render (#491). A sustained rate means clients are \
         sending viewports outside the cacheable envelope (extreme bbox/pixel \
         aspect mismatch) and re-render every frame",
    )
});

/// Standard cache metrics labelled by collection; callers hold the
/// scrape-state lock. Every series of a collection exists from the first
/// scrape that finds its engine, counters at 0 before any lookup, so a
/// hit-ratio panel shows a cache no one has read yet; a reload that removes
/// the collection drops them ([`per_collection`], #1307).
struct CollectionCacheMetricSet {
    counters: [IntCounterVec; 2],
    gauges: [IntGaugeVec; 2],
    entries: Option<IntGaugeVec>,
    churn: ChurnMetricSet,
    /// `{prefix}_bypass_total`: reads that went around the cache (#1308).
    bypass: Option<IntCounterVec>,
}

/// What a scrape last fed a [`CollectionCacheMetricSet`] for one
/// collection's cache.
#[derive(Debug, Clone, Copy, Default)]
struct CacheSeen {
    hits_misses: (u64, u64),
    churn: ds_cache::Churn,
}

impl CollectionCacheMetricSet {
    fn new(prefix: &str, display: &str, with_entries: bool, with_bypass: bool) -> Self {
        let counters = ["hits", "misses"].map(|suffix| {
            per_collection(
                IntCounterVec::new(
                    Opts::new(
                        format!("{prefix}_{suffix}_total"),
                        format!("{display} {suffix}"),
                    ),
                    &["collection"],
                )
                .unwrap(),
            )
        });
        let gauges = [
            ("bytes", "Resident bytes"),
            ("capacity_bytes", "Configured capacity in bytes"),
        ]
        .map(|(suffix, help)| {
            per_collection(
                IntGaugeVec::new(
                    Opts::new(format!("{prefix}_{suffix}"), format!("{display}: {help}")),
                    &["collection"],
                )
                .unwrap(),
            )
        });
        let entries = with_entries.then(|| {
            per_collection(
                IntGaugeVec::new(
                    Opts::new(
                        format!("{prefix}_entries"),
                        format!("{display}: Entries held"),
                    ),
                    &["collection"],
                )
                .unwrap(),
            )
        });
        let churn = ChurnMetricSet::new(
            &format!("{prefix}_evictions_total"),
            &format!("{prefix}_evicted_bytes_total"),
            &format!("{prefix}_inserted_bytes_total"),
            &format!("{prefix}_refused_total"),
            &format!("{prefix}_ghost_hits_total"),
            &format!("{prefix}_fills_total"),
            &format!("{prefix}_fill_seconds_total"),
            display,
            true,
        );
        let bypass = with_bypass.then(|| {
            per_collection(
                IntCounterVec::new(
                    Opts::new(
                        format!("{prefix}_bypass_total"),
                        format!(
                            "{display}: reads that went around it, a window of more fields \
                             than it holds, read without inserting. Neither hits nor misses"
                        ),
                    ),
                    &["collection"],
                )
                .unwrap(),
            )
        });
        Self {
            counters,
            gauges,
            entries,
            churn,
            bypass,
        }
    }

    /// Feed one scrape's snapshot. `entries` only lands if the set was
    /// built `with_entries`.
    fn update(
        &self,
        collection: &str,
        metrics: ds_cache::CacheMetrics,
        entries: Option<u64>,
        previous: &mut CacheSeen,
    ) {
        let current = (metrics.hits, metrics.misses);
        let seen = previous.hits_misses;
        // A backward step is a replaced cache: rebaseline without a spike.
        let deltas = if current.0 >= seen.0 && current.1 >= seen.1 {
            [current.0 - seen.0, current.1 - seen.1]
        } else {
            [0, 0]
        };
        previous.hits_misses = current;
        // Always touched, so both series exist before the first lookup.
        for (counter, delta) in self.counters.iter().zip(deltas) {
            counter.with_label_values(&[collection]).inc_by(delta);
        }
        for (gauge, value) in self
            .gauges
            .iter()
            .zip([metrics.bytes, metrics.capacity_bytes])
        {
            gauge
                .with_label_values(&[collection])
                .set(value.min(i64::MAX as u64) as i64);
        }
        if let (Some(gauge), Some(n)) = (&self.entries, entries) {
            gauge
                .with_label_values(&[collection])
                .set(n.min(i64::MAX as u64) as i64);
        }
        let delta = self
            .churn
            .update(&[collection], metrics.churn, &mut previous.churn);
        if let Some(bypass) = &self.bypass {
            bypass
                .with_label_values(&[collection])
                .inc_by(delta.bypasses);
        }
    }
}

// Compressed GRIB messages are shared by all level views of a source.
static GRIB_MESSAGE_CACHE_METRICS: LazyLock<CollectionCacheMetricSet> = LazyLock::new(|| {
    CollectionCacheMetricSet::new(
        "grib_message_cache",
        "GRIB compressed-message cache",
        false,
        false,
    )
});
// Point indexes of CCSDS (#1300) and complex-packed (#1302) messages, per
// source like the message cache.
static GRIB_POINT_INDEX_CACHE_METRICS: LazyLock<CollectionCacheMetricSet> = LazyLock::new(|| {
    CollectionCacheMetricSet::new(
        "grib_point_index_cache",
        "GRIB point-index cache",
        false,
        false,
    )
});
static GRIB_UNSTRUCTURED_GRID_BYTES: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    collection_gauge(
        "grib_unstructured_grid_bytes",
        "Bytes of the tables that place a GRIB source's unstructured grids' cells",
    )
});
static GRIB_POINT_FIELDS: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let counter = IntCounterVec::new(
        Opts::new(
            "grib_point_fields_total",
            "GRIB position-query fields by path: partial (through a point index, \
             the CCSDS blocks or complex-packed rows the points need) or full \
             (a decoded grid)",
        ),
        &["collection", "path"],
    )
    .unwrap();
    per_collection(counter)
});
static GRIB_POINT_FETCHES: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let counter = IntCounterVec::new(
        Opts::new(
            "grib_point_fetches_total",
            "GRIB position-query GETs by mode: whole messages, prefixes of unindexed \
             messages, ranges of indexed blocks or rows, continuations of short reads",
        ),
        &["collection", "mode"],
    )
    .unwrap();
    per_collection(counter)
});
static GRIB_POINT_FETCH_BYTES: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let counter = IntCounterVec::new(
        Opts::new(
            "grib_point_fetch_bytes_total",
            "Bytes GRIB position queries fetched by mode, as grib_point_fetches_total",
        ),
        &["collection", "mode"],
    )
    .unwrap();
    per_collection(counter)
});
// The pre-warm of the messages position queries read, as a new run's steps
// are catalogued (#1335), per source like the message cache it fills.
static GRIB_PREWARM_GETS: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let counter = IntCounterVec::new(
        Opts::new(
            "grib_prewarm_gets_total",
            "GETs the GRIB pre-warm made for a new run's messages of the parameters \
             position queries read",
        ),
        &["collection"],
    )
    .unwrap();
    per_collection(counter)
});
static GRIB_PREWARM_BYTES: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let counter = IntCounterVec::new(
        Opts::new(
            "grib_prewarm_bytes_total",
            "Bytes the GRIB pre-warm fetched, as grib_prewarm_gets_total",
        ),
        &["collection"],
    )
    .unwrap();
    per_collection(counter)
});
static GRIB_PREWARM_HITS: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let counter = IntCounterVec::new(
        Opts::new(
            "grib_prewarm_hits_total",
            "Pre-warmed GRIB messages a request then read from the message cache, \
             each counted at its first read",
        ),
        &["collection"],
    )
    .unwrap();
    per_collection(counter)
});
// The map read-ahead of the next steps a WMS/Maps/Tiles render will draw
// (#1335), per source; families of their own so the pre-warm's keep theirs.
static GRIB_READ_AHEAD_GETS: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let counter = IntCounterVec::new(
        Opts::new(
            "grib_read_ahead_gets_total",
            "GETs the GRIB map read-ahead made for the messages of the steps after \
             a frame a map drew",
        ),
        &["collection"],
    )
    .unwrap();
    per_collection(counter)
});
static GRIB_READ_AHEAD_BYTES: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let counter = IntCounterVec::new(
        Opts::new(
            "grib_read_ahead_bytes_total",
            "Bytes the GRIB map read-ahead fetched, as grib_read_ahead_gets_total",
        ),
        &["collection"],
    )
    .unwrap();
    per_collection(counter)
});
static GRIB_READ_AHEAD_HITS: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let counter = IntCounterVec::new(
        Opts::new(
            "grib_read_ahead_hits_total",
            "GRIB messages the map read-ahead fetched that a request then read, \
             each counted at its first read, a request that joined the fetch included",
        ),
        &["collection"],
    )
    .unwrap();
    per_collection(counter)
});
static ZARR_DECODED_CACHE_METRICS: LazyLock<CollectionCacheMetricSet> = LazyLock::new(|| {
    CollectionCacheMetricSet::new(
        "zarr_decoded_cache",
        "Zarr decoded chunk cache",
        false,
        false,
    )
});
// A plain Zarr store's object cache (`[zarr] cache_mb`, #1307).
static ZARR_OBJECT_CACHE_METRICS: LazyLock<CollectionCacheMetricSet> = LazyLock::new(|| {
    CollectionCacheMetricSet::new("zarr_object_cache", "Zarr object cache", false, false)
});
// An Icechunk repository's payload cache (`[zarr] cache_mb`, #1353): the
// compressed byte ranges read from its chunk objects.
static ZARR_ICECHUNK_PAYLOAD_CACHE_METRICS: LazyLock<CollectionCacheMetricSet> =
    LazyLock::new(|| {
        CollectionCacheMetricSet::new(
            "zarr_icechunk_payload_cache",
            "Zarr Icechunk payload cache",
            false,
            false,
        )
    });
// Icechunk does its own storage I/O, outside ds-storage's counters (#1353).
static ZARR_ICECHUNK_STORAGE_REQUESTS: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let counter = IntCounterVec::new(
        Opts::new(
            "zarr_icechunk_storage_requests_total",
            "Storage requests an Icechunk repository issued: each part of a ranged \
             read, listing and Icechunk retry; HTTP-client retries not included",
        ),
        &["collection"],
    )
    .unwrap();
    per_collection(counter)
});
static ZARR_ICECHUNK_STORAGE_READ_BYTES: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let counter = IntCounterVec::new(
        Opts::new(
            "zarr_icechunk_storage_read_bytes_total",
            "Bytes the bodies of an Icechunk repository's storage reads yielded",
        ),
        &["collection"],
    )
    .unwrap();
    per_collection(counter)
});
// What an Icechunk collection fetched ahead of its reads (#1353).
static ZARR_ICECHUNK_PREFETCHED: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let counter = IntCounterVec::new(
        Opts::new(
            "zarr_icechunk_prefetched_ranges_total",
            "Cold inner chunks a query planned to fetch together ahead of its decodes, each \
             counted once by outcome: used (a decode took it), unused (dropped after 30 s \
             with no decode asking), skipped (cached or staged already, or inline or \
             absent), serial (no staging room, or under half the read budget free), failed, \
             expired (the request deadline ended the fetch)",
        ),
        &["collection", "outcome"],
    )
    .unwrap();
    per_collection(counter)
});
// Ranges an Icechunk collection fetched ahead and no decode has taken yet,
// held outside its payload cache (#1353), like the store gauges of #1307.
pub(crate) static ZARR_ICECHUNK_STAGED_BYTES: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    collection_gauge(
        "zarr_icechunk_staged_bytes",
        "Bytes of the chunk ranges an Icechunk collection fetched ahead of their decodes \
         and no decode has taken yet, held outside the payload cache; at most one payload \
         cache shard",
    )
});
static ZARR_ICECHUNK_PRELOADS_STOPPED: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let counter = IntCounterVec::new(
        Opts::new(
            "zarr_icechunk_preloads_stopped_total",
            "Catalog builds that published before loading every manifest and shard index \
             ahead, at the preload's time bound",
        ),
        &["collection"],
    )
    .unwrap();
    per_collection(counter)
});
static ZARR_READ_USED: LazyLock<IntGauge> = LazyLock::new(|| {
    int_gauge(
        "zarr_read_reserved_bytes",
        "Reserved Zarr source/decode working-set estimate",
    )
});
static ZARR_READ_PEAK: LazyLock<IntGauge> = LazyLock::new(|| {
    int_gauge(
        "zarr_read_reserved_peak_bytes",
        "Most Zarr source/decode working-set estimate reserved at once since the previous scrape",
    )
});
static ZARR_READ_LIMIT: LazyLock<IntGauge> = LazyLock::new(|| {
    int_gauge(
        "zarr_read_capacity_bytes",
        "Zarr source/decode admission capacity",
    )
});
static ZARR_READ_REJECTED: LazyLock<DeltaCounter> = LazyLock::new(|| {
    DeltaCounter::new(
        "zarr_read_rejected_total",
        "Zarr reads rejected by source/decode memory admission",
    )
});

// GRIB grid cache (per source, shared by its level collections).
static GRID_CACHE_METRICS: LazyLock<CollectionCacheMetricSet> =
    LazyLock::new(|| CollectionCacheMetricSet::new("grid_cache", "GRIB grid cache", true, true));

/// Tracks the last observed (hits, misses) snapshot, and for the cache
/// families a cache's churn ([`CacheSeen`]), per (cache_kind, collection)
/// for the **labelled per-collection** cache families, so that the metrics
/// handler can convert cumulative cache counters into monotonically-increasing
/// Prometheus counters via delta tracking. (The unlabelled global caches use
/// [`CacheMetricSet`]/[`DeltaCounter`], which carry their own last-seen state.)
///
/// On collection reload the underlying cache is replaced with a fresh one
/// (hits/misses reset to 0), which we detect as a decrease and treat as the
/// new baseline.
static CACHE_COUNTER_STATE: LazyLock<Mutex<CacheCounterState>> =
    LazyLock::new(|| Mutex::new(CacheCounterState::default()));

#[derive(Default)]
struct CacheCounterState {
    tile: HashMap<String, CacheSeen>,
    grid: HashMap<String, CacheSeen>,
    grib_message: HashMap<String, CacheSeen>,
    grib_point_index: HashMap<String, CacheSeen>,
    /// GRIB position fields `(partial, full)` per source (#1300), same
    /// reload-rebaseline scheme.
    grib_point_fields: HashMap<String, (u64, u64)>,
    /// GRIB point-path `(GETs, bytes)` per mode, per source (#1301), same
    /// reload-rebaseline scheme.
    grib_point_fetches: HashMap<String, [(u64, u64); 4]>,
    /// GRIB pre-warm `[GETs, bytes, hits]` per source (#1335).
    grib_prewarm: HashMap<String, [u64; 3]>,
    /// GRIB map read-ahead `[GETs, bytes, hits]` per source (#1335).
    grib_read_ahead: HashMap<String, [u64; 3]>,
    zarr_decoded: HashMap<String, CacheSeen>,
    zarr_object: HashMap<String, CacheSeen>,
    zarr_icechunk_payload: HashMap<String, CacheSeen>,
    /// Icechunk storage `[requests, bytes]` per collection (#1353).
    zarr_icechunk_storage: HashMap<String, [u64; 2]>,
    /// Icechunk read-ahead `[used, unused, skipped, serial, failed,
    /// expired, preloads stopped]` per collection (#1353).
    zarr_icechunk_read_ahead: HashMap<String, [u64; 7]>,
    /// PostGIS per-collection `(refreshes, refresh_failures, pings, ping_failures)`
    /// last-scraped values. Engines are replaced on reload (counts reset), so
    /// the scrape rebaselines on a backward step — see `metrics_handler`.
    postgis: HashMap<String, (u64, u64, u64, u64)>,
    /// Nowcast per-collection `(generations, failures)` last-scraped values —
    /// same reload-rebaseline scheme.
    nowcast: HashMap<String, (u64, u64)>,
    /// Nowcast per-collection tracker counters `(births, deaths,
    /// pass1_matches, pass2_matches, velocity_clamps)` last-scraped values
    /// (#643).
    nowcast_tracks: HashMap<String, (u64, u64, u64, u64, u64)>,
    /// Nowcast per-collection fixed-lead pair counts `[scored, no_analysis,
    /// grid_mismatch]` per lead (#648), same scheme.
    nowcast_leads: HashMap<String, Vec<[u64; 3]>>,
    /// WIS2 pipeline counters per collection (received, one per drop
    /// reason, reconnects, downloads, download failures, integrity
    /// unverified).
    wis2: HashMap<String, [u64; WIS2_COUNTERS]>,
    /// CAP engine counters per collection (superseded, wis2 ingested,
    /// rejected, deletions, hints attached, hints rejected, evicted,
    /// evicted valid).
    cap: HashMap<String, [u64; 8]>,
    /// BUFR engine counters per collection (`Health::counters` order).
    bufr: HashMap<String, [u64; engine_bufr::health::COUNTERS]>,
    /// Station-grid per-collection `[analyses, failures]` (#1082).
    station_grid: HashMap<String, [u64; 2]>,
    /// Period per-collection `[polls, frame reads]` (#1379).
    period: HashMap<String, [u64; 2]>,
    /// PVOL scan `[ok, failed, cached, parsed, read failures, parse
    /// failures]` per source (#193).
    pvol_scans: HashMap<String, [u64; 6]>,
    /// The 429s each rate-limited remote host has answered (#1290), and
    /// each S3 bucket's throttling answers (#1530). A host counts from
    /// process start and never resets, a bucket from when a store was
    /// first built on it; the same delta scheme as the others all the
    /// same. Its keys are the hosts whose series are on `/metrics`.
    storage_host_throttled: HashMap<String, [u64; 1]>,
}

impl CacheCounterState {
    /// Drop the last-seen counts of `removed` collections (#1307). Hosts
    /// are not collections and keep theirs.
    fn forget(&mut self, removed: &HashSet<&str>) {
        fn drop_keys<V>(map: &mut HashMap<String, V>, removed: &HashSet<&str>) {
            map.retain(|id, _| !removed.contains(id.as_str()));
        }
        let Self {
            tile,
            grid,
            grib_message,
            grib_point_index,
            grib_point_fields,
            grib_point_fetches,
            grib_prewarm,
            grib_read_ahead,
            zarr_decoded,
            zarr_object,
            zarr_icechunk_payload,
            zarr_icechunk_storage,
            zarr_icechunk_read_ahead,
            postgis,
            nowcast,
            nowcast_tracks,
            nowcast_leads,
            wis2,
            cap,
            bufr,
            station_grid,
            period,
            pvol_scans,
            storage_host_throttled: _,
        } = self;
        drop_keys(tile, removed);
        drop_keys(grid, removed);
        drop_keys(grib_message, removed);
        drop_keys(grib_point_index, removed);
        drop_keys(grib_point_fields, removed);
        drop_keys(grib_point_fetches, removed);
        drop_keys(grib_prewarm, removed);
        drop_keys(grib_read_ahead, removed);
        drop_keys(zarr_decoded, removed);
        drop_keys(zarr_object, removed);
        drop_keys(zarr_icechunk_payload, removed);
        drop_keys(zarr_icechunk_storage, removed);
        drop_keys(zarr_icechunk_read_ahead, removed);
        drop_keys(postgis, removed);
        drop_keys(nowcast, removed);
        drop_keys(nowcast_tracks, removed);
        drop_keys(nowcast_leads, removed);
        drop_keys(wis2, removed);
        drop_keys(cap, removed);
        drop_keys(bufr, removed);
        drop_keys(station_grid, removed);
        drop_keys(period, removed);
        drop_keys(pvol_scans, removed);
    }
}

// Period products (#1379): the windows' grids, 6 bytes a cell each (a
// re-sum adds one window's while it runs), and the source frames the polls
// read: one per window and step, plus the frame that got its successor,
// plus a re-sum's share.
static PERIOD_GRID_BYTES: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    collection_gauge(
        "period_grid_bytes",
        "Bytes of a period collection's window grids, a re-sum in progress included",
    )
});

static PERIOD_FRAME_READS_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let counter = IntCounterVec::new(
        Opts::new(
            "period_frame_reads_total",
            "Source frames a period collection's polls read",
        ),
        &["collection"],
    )
    .unwrap();
    per_collection(counter)
});

static PERIOD_POLLS_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let counter = IntCounterVec::new(
        Opts::new(
            "period_polls_total",
            "Polls a period collection ran against its source",
        ),
        &["collection"],
    )
    .unwrap();
    per_collection(counter)
});

// Station grids (#1082): the stations behind the latest analysis is the
// first thing to check when one looks wrong.
static STATION_GRID_STATIONS: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    let gauge = IntGaugeVec::new(
        Opts::new(
            "station_grid_stations",
            "Stations the latest analysis of a station-grid parameter was computed from",
        ),
        &["collection", "parameter"],
    )
    .unwrap();
    per_collection(gauge)
});

static STATION_GRID_ANALYSES_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let counter = IntCounterVec::new(
        Opts::new(
            "station_grid_analyses_total",
            "Station-grid analyses computed (request misses and pre-computes)",
        ),
        &["collection"],
    )
    .unwrap();
    per_collection(counter)
});

static STATION_GRID_FAILURES_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let counter = IntCounterVec::new(
        Opts::new(
            "station_grid_failures_total",
            "Station-grid analyses and source reads that failed",
        ),
        &["collection"],
    )
    .unwrap();
    per_collection(counter)
});

static STATION_GRID_LAST_ANALYSIS_MS: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    let gauge = IntGaugeVec::new(
        Opts::new(
            "station_grid_last_analysis_ms",
            "Wall-clock duration of the most recent station-grid analysis",
        ),
        &["collection"],
    )
    .unwrap();
    per_collection(gauge)
});

// Leave-one-out residuals (#1206): how well the analysis fits its stations.
static STATION_GRID_LOO_RMSE: LazyLock<GaugeVec> = LazyLock::new(|| {
    let gauge = GaugeVec::new(
        Opts::new(
            "station_grid_loo_rmse",
            "RMSE of the leave-one-out residuals of the latest analysis of a station-grid \
             parameter, in the parameter's units",
        ),
        &["collection", "parameter"],
    )
    .unwrap();
    per_collection(gauge)
});

static STATION_GRID_LOO_RESIDUALS: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    let gauge = IntGaugeVec::new(
        Opts::new(
            "station_grid_loo_residuals",
            "Stations of the latest analysis of a station-grid parameter with a leave-one-out \
             residual (another station within the search radius)",
        ),
        &["collection", "parameter"],
    )
    .unwrap();
    per_collection(gauge)
});

/// Export one nowcast's fixed-lead skill (#648): the pair counters by the
/// reload-rebaseline delta scheme, touched from boot, and the latest
/// pair's gauges, removed while that pair had no echo at a threshold.
fn update_nowcast_lead_skill(
    collection: &str,
    leads: &engine_nowcast::lead_skill::LeadSkills,
    counter_state: &mut CacheCounterState,
) {
    use engine_nowcast::lead_skill::{SkipReason, SKILL_THRESHOLDS};
    let counts: Vec<[u64; 3]> = leads
        .iter()
        .map(|l| {
            [
                l.scored_pairs,
                l.skipped_no_analysis,
                l.skipped_grid_mismatch,
            ]
        })
        .collect();
    let seen = counter_state
        .nowcast_leads
        .entry(collection.to_string())
        .or_insert_with(|| vec![[0; 3]; counts.len()]);
    let backward = seen.len() != counts.len()
        || counts
            .iter()
            .zip(seen.iter())
            .any(|(now, was)| now.iter().zip(was).any(|(n, w)| n < w));
    for ((lead, now), was) in leads.iter().zip(&counts).zip(seen.iter()) {
        let delta = |i: usize| if backward { 0 } else { now[i] - was[i] };
        let lead_label = lead.lead_minutes.to_string();
        NOWCAST_LEAD_SCORED_PAIRS
            .with_label_values(&[collection, &lead_label])
            .inc_by(delta(0));
        for (i, reason) in [(1, SkipReason::NoAnalysis), (2, SkipReason::GridMismatch)] {
            NOWCAST_LEAD_SKIPPED_PAIRS
                .with_label_values(&[collection, &lead_label, reason.label()])
                .inc_by(delta(i));
        }
        for (threshold, scored) in SKILL_THRESHOLDS.iter().zip(lead.csi_permille) {
            let labels = [collection, lead_label.as_str(), &threshold.to_string()];
            match scored {
                Some((csi, persistence)) => {
                    NOWCAST_LEAD_CSI.with_label_values(&labels).set(csi as i64);
                    NOWCAST_LEAD_PERSISTENCE_CSI
                        .with_label_values(&labels)
                        .set(persistence as i64);
                }
                None => {
                    // Err = never set: nothing to remove.
                    let _ = NOWCAST_LEAD_CSI.remove_label_values(&labels);
                    let _ = NOWCAST_LEAD_PERSISTENCE_CSI.remove_label_values(&labels);
                }
            }
        }
    }
    *seen = counts;
}

/// Set the leave-one-out gauges from each engine's latest analyses,
/// dropping the series of collections and parameters that have none.
fn update_station_grid_residual_gauges(engines: &[Arc<engine_station_grid::StationGridEngine>]) {
    STATION_GRID_LOO_RMSE.reset();
    STATION_GRID_LOO_RESIDUALS.reset();
    for engine in engines {
        let collection = engine.collection_id();
        for (parameter, summary) in engine.residual_summaries() {
            let Some(summary) = summary else {
                continue;
            };
            STATION_GRID_LOO_RESIDUALS
                .with_label_values(&[collection, &parameter])
                .set(summary.count as i64);
            if let Some(rmse) = summary.rmse {
                STATION_GRID_LOO_RMSE
                    .with_label_values(&[collection, &parameter])
                    .set(rmse);
            }
        }
    }
}

static STATION_GRID_CACHE_METRICS: LazyLock<CacheMetricSet> = LazyLock::new(|| {
    CacheMetricSet::new(
        "station_grid_cache",
        "station-grid analysis cache",
        None,
        None,
        false,
    )
});
static STATION_GRID_COMPUTE_USED: LazyLock<IntGauge> = LazyLock::new(|| {
    int_gauge(
        "station_grid_compute_reserved_bytes",
        "Bytes reserved by station-grid analyses being computed",
    )
});
static STATION_GRID_COMPUTE_PEAK: LazyLock<IntGauge> = LazyLock::new(|| {
    int_gauge(
        "station_grid_compute_reserved_peak_bytes",
        "Most bytes station-grid analyses reserved at once since the previous scrape",
    )
});
static STATION_GRID_COMPUTE_LIMIT: LazyLock<IntGauge> = LazyLock::new(|| {
    int_gauge(
        "station_grid_compute_capacity_bytes",
        "Station-grid computation admission capacity",
    )
});
static STATION_GRID_COMPUTE_REJECTED: LazyLock<DeltaCounter> = LazyLock::new(|| {
    DeltaCounter::new(
        "station_grid_compute_rejected_total",
        "Station-grid analyses rejected by computation memory admission",
    )
});

static NOWCAST_CELL_BIRTHS_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let counter = IntCounterVec::new(
        Opts::new(
            "nowcast_cell_births_total",
            "Storm-cell tracks born (blob matched no previous track) — #643",
        ),
        &["collection"],
    )
    .unwrap();
    per_collection(counter)
});

static NOWCAST_CELL_DEATHS_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let counter = IntCounterVec::new(
        Opts::new(
            "nowcast_cell_deaths_total",
            "Storm-cell tracks retired (previous track matched no blob) — #643",
        ),
        &["collection"],
    )
    .unwrap();
    per_collection(counter)
});

static NOWCAST_CELL_PASS1_MATCHES_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let counter = IntCounterVec::new(
        Opts::new(
            "nowcast_cell_pass1_matches_total",
            "Storm-cell matches made on the motion-compensated pass; the denominator for the pass-2 share",
        ),
        &["collection"],
    )
    .unwrap();
    per_collection(counter)
});

static NOWCAST_CELL_PASS2_MATCHES_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let counter = IntCounterVec::new(
        Opts::new(
            "nowcast_cell_pass2_matches_total",
            "Storm-cell matches made on the raw-position fallback pass; a rising share of all matches is the first sign of identity swaps (#639)",
        ),
        &["collection"],
    )
    .unwrap();
    per_collection(counter)
});

static NOWCAST_CELL_VELOCITY_CLAMPS_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let counter = IntCounterVec::new(
        Opts::new(
            "nowcast_cell_velocity_clamps_total",
            "Storm-cell displacements clamped at MAX_CELL_SPEED_MS before the velocity EMA — jumps the tracker already rejected as motion",
        ),
        &["collection"],
    )
    .unwrap();
    per_collection(counter)
});

static NOWCAST_GENERATIONS: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let counter = IntCounterVec::new(
        Opts::new(
            "nowcast_generations_total",
            "Nowcast generations produced (one per new source frame)",
        ),
        &["collection"],
    )
    .unwrap();
    per_collection(counter)
});

static NOWCAST_GENERATION_FAILURES: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let counter = IntCounterVec::new(
        Opts::new(
            "nowcast_generation_failures_total",
            "Nowcast generations that failed (source fetch or extrapolation error)",
        ),
        &["collection"],
    )
    .unwrap();
    per_collection(counter)
});

static NOWCAST_LAST_GENERATION_MS: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    let gauge = IntGaugeVec::new(
        Opts::new(
            "nowcast_last_generation_duration_ms",
            "Wall-clock duration of the most recent nowcast generation",
        ),
        &["collection"],
    )
    .unwrap();
    per_collection(gauge)
});

static NOWCAST_SOURCE_LAG_SECONDS: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    let gauge = IntGaugeVec::new(
        Opts::new(
            "nowcast_source_lag_seconds",
            "Age of the source anchor frame when the last generation finished",
        ),
        &["collection"],
    )
    .unwrap();
    per_collection(gauge)
});

static NOWCAST_RETAINED_GENERATIONS: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    let gauge = IntGaugeVec::new(
        Opts::new(
            "nowcast_retained_generations",
            "Generations currently retained (reference_time pinning window)",
        ),
        &["collection"],
    )
    .unwrap();
    per_collection(gauge)
});

static NOWCAST_FRAMES: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    let gauge = IntGaugeVec::new(
        Opts::new(
            "nowcast_frames",
            "Frames (analysis + leads) in the latest nowcast generation",
        ),
        &["collection"],
    )
    .unwrap();
    per_collection(gauge)
});

// The frames a nowcast holds (#1307): exact, width × height × frames × 1
// byte (u8 source) or 4 (f32 fallback), over the retained generations and
// the fixed-lead skill ring (#648).
static NOWCAST_FRAME_BYTES: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    collection_gauge(
        "nowcast_frame_bytes",
        "Bytes of the frames a nowcast collection holds: its retained generations and the \
         forecasts its fixed-lead skill scoring holds until their valid time",
    )
});

static NOWCAST_LEAD1_CSI: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    let gauge = IntGaugeVec::new(
        Opts::new(
            "nowcast_lead1_csi_permille",
            "Realized lead-1 skill: CSI x1000 of the previous generation's \
             prediction scored against the newest analysis frame (#542)",
        ),
        &["collection"],
    )
    .unwrap();
    per_collection(gauge)
});

static NOWCAST_LEAD1_PERSISTENCE_CSI: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    let gauge = IntGaugeVec::new(
        Opts::new(
            "nowcast_lead1_persistence_csi_permille",
            "Persistence baseline for nowcast_lead1_csi_permille: CSI x1000 \
             of the previous analysis frame scored against the newest one",
        ),
        &["collection"],
    )
    .unwrap();
    per_collection(gauge)
});

// Skill at fixed leads (#648): the forecast issued `lead` minutes before an
// analysis, scored against it at `threshold` next to persistence at the
// same lead. Bounded labels: two leads × two thresholds.
static NOWCAST_LEAD_CSI: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    let gauge = IntGaugeVec::new(
        Opts::new(
            "nowcast_lead_csi_permille",
            "Realized skill at a fixed lead: CSI x1000 of the forecast issued `lead` minutes \
             before an analysis, scored against it at `threshold` (source units, dBZ) over the \
             pixels forecast, persistence and analysis all cover; latest pair, absent when it \
             had no echo at that threshold (#648)",
        ),
        &["collection", "lead", "threshold"],
    )
    .unwrap();
    per_collection(gauge)
});

static NOWCAST_LEAD_PERSISTENCE_CSI: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    let gauge = IntGaugeVec::new(
        Opts::new(
            "nowcast_lead_persistence_csi_permille",
            "Persistence baseline for nowcast_lead_csi_permille: CSI x1000 of the analysis the \
             forecast was issued from, scored against the same analysis on the same pixels",
        ),
        &["collection", "lead", "threshold"],
    )
    .unwrap();
    per_collection(gauge)
});

static NOWCAST_LEAD_SCORED_PAIRS: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let counter = IntCounterVec::new(
        Opts::new(
            "nowcast_lead_scored_pairs_total",
            "Fixed-lead forecasts scored against the analysis at their valid time (#648); \
             one per lead time while the source delivers every frame",
        ),
        &["collection", "lead"],
    )
    .unwrap();
    per_collection(counter)
});

static NOWCAST_LEAD_SKIPPED_PAIRS: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let counter = IntCounterVec::new(
        Opts::new(
            "nowcast_lead_skipped_pairs_total",
            "Fixed-lead forecasts dropped unscored (#648): no_analysis = no generation at \
             exactly their valid time, grid_mismatch = the working grid changed",
        ),
        &["collection", "lead", "reason"],
    )
    .unwrap();
    per_collection(counter)
});

static RENDER_SEMAPHORE_AVAILABLE: LazyLock<IntGauge> = LazyLock::new(|| {
    let gauge = IntGauge::new(
        "render_semaphore_available",
        "Available render semaphore permits",
    )
    .unwrap();
    REGISTRY.register(Box::new(gauge.clone())).unwrap();
    gauge
});

static RENDER_SEMAPHORE_TOTAL: LazyLock<IntGauge> = LazyLock::new(|| {
    let gauge = IntGauge::new("render_semaphore_total", "Total render semaphore permits").unwrap();
    REGISTRY.register(Box::new(gauge.clone())).unwrap();
    gauge
});

static RENDER_QUEUE_DEPTH: LazyLock<IntGauge> = LazyLock::new(|| {
    int_gauge(
        "render_queue_depth",
        "Requests waiting for raster memory or a shared render slot",
    )
});
static RENDER_QUEUE_CAPACITY: LazyLock<IntGauge> = LazyLock::new(|| {
    int_gauge(
        "render_queue_capacity",
        "Maximum requests waiting for raster memory or a shared render slot",
    )
});
static RENDER_QUEUE_REJECTED: LazyLock<DeltaCounter> = LazyLock::new(|| {
    DeltaCounter::new(
        "render_queue_rejected_total",
        "Requests rejected immediately because the render queue was full",
    )
});
// Cold 3D Tiles contents waiting for the 3D content pool, in a queue of
// their own (#1610).
static TILES3D_QUEUE_DEPTH: LazyLock<IntGauge> = LazyLock::new(|| {
    int_gauge(
        "tiles3d_queue_depth",
        "3D Tiles content computations waiting for a content slot",
    )
});
static TILES3D_QUEUE_CAPACITY: LazyLock<IntGauge> = LazyLock::new(|| {
    int_gauge(
        "tiles3d_queue_capacity",
        "Maximum 3D Tiles content computations waiting for a content slot",
    )
});
static TILES3D_QUEUE_REJECTED: LazyLock<DeltaCounter> = LazyLock::new(|| {
    DeltaCounter::new(
        "tiles3d_queue_rejected_total",
        "3D Tiles content requests rejected immediately because their queue was full",
    )
});
/// By `stage` (#147): a render that expires is never in
/// `render_phase_seconds`, so this says whether it ran out of time waiting
/// for admission or while rendering.
static RENDER_DEADLINES: LazyLock<[DeltaCounter; 2]> = LazyLock::new(|| {
    ["queue", "render"].map(|stage| {
        DeltaCounter::labelled(
            "render_deadline_exceeded_total",
            "Requests exceeding their queue plus execution deadline. stage: queue = waiting \
             for raster memory or a render slot, render = after admission",
            "stage",
            stage,
        )
    })
});

static RENDER_MEMORY_AVAILABLE: LazyLock<IntGauge> = LazyLock::new(|| {
    int_gauge(
        "render_budget_available_bytes",
        "Available transient raster render budget",
    )
});
static RENDER_MEMORY_PEAK: LazyLock<IntGauge> = LazyLock::new(|| {
    int_gauge(
        "render_budget_reserved_peak_bytes",
        "Most transient raster render budget reserved at once since the previous scrape",
    )
});
static RENDER_MEMORY_TOTAL: LazyLock<IntGauge> = LazyLock::new(|| {
    int_gauge(
        "render_budget_total_bytes",
        "Total transient raster render budget",
    )
});
/// By `reason`: `oversize` is an immediate 503, `deadline` a memory wait
/// that expired (also counted in `render_deadline_exceeded_total`).
static RENDER_MEMORY_REJECTED: LazyLock<[DeltaCounter; 2]> = LazyLock::new(|| {
    ["oversize", "deadline"].map(|reason| {
        DeltaCounter::labelled(
            "render_budget_rejected_total",
            "Raster requests too large for memory admission or timed out waiting for memory. \
             reason: oversize = rejected at once, deadline = expired waiting for memory",
            "reason",
            reason,
        )
    })
});
// EDR response bodies in memory (#1041): one process-wide byte budget,
// `MC_EDR_RESPONSE_MEMORY_MB`.
static EDR_RESPONSE_USED: LazyLock<IntGauge> = LazyLock::new(|| {
    int_gauge(
        "edr_response_reserved_bytes",
        "Reserved EDR response body memory",
    )
});
static EDR_RESPONSE_PEAK: LazyLock<IntGauge> = LazyLock::new(|| {
    int_gauge(
        "edr_response_reserved_peak_bytes",
        "Most EDR response body memory reserved at once since the previous scrape",
    )
});
static EDR_RESPONSE_LIMIT: LazyLock<IntGauge> = LazyLock::new(|| {
    int_gauge(
        "edr_response_capacity_bytes",
        "EDR response body memory capacity",
    )
});
static EDR_RESPONSE_REJECTED: LazyLock<DeltaCounter> = LazyLock::new(|| {
    DeltaCounter::new(
        "edr_response_rejected_total",
        "EDR responses rejected by memory admission",
    )
});
// Features item bodies in memory (#1610): one process-wide byte budget,
// `[memory.caches] features_response`.
static FEATURES_RESPONSE_USED: LazyLock<IntGauge> = LazyLock::new(|| {
    int_gauge(
        "features_response_reserved_bytes",
        "Reserved Features items response memory",
    )
});
static FEATURES_RESPONSE_PEAK: LazyLock<IntGauge> = LazyLock::new(|| {
    int_gauge(
        "features_response_reserved_peak_bytes",
        "Most Features items response memory reserved at once since the previous scrape",
    )
});
static FEATURES_RESPONSE_LIMIT: LazyLock<IntGauge> = LazyLock::new(|| {
    int_gauge(
        "features_response_capacity_bytes",
        "Features items response memory capacity",
    )
});
static FEATURES_RESPONSE_REJECTED: LazyLock<DeltaCounter> = LazyLock::new(|| {
    DeltaCounter::new(
        "features_response_rejected_total",
        "Features items responses rejected by memory admission",
    )
});

/// The `*_reserved_peak_bytes` gauge of an admission budget, by its id in
/// the memory plan (#1307). A budget missing here gets no peak gauge, which
/// `cache_plan::tests::every_cache_and_budget_on_metrics_is_in_the_plan`
/// catches.
fn budget_peak_gauge(id: &str) -> Option<&'static IntGauge> {
    let gauge = match id {
        "render_budget" => &RENDER_MEMORY_PEAK,
        "edr_response" => &EDR_RESPONSE_PEAK,
        "features_response" => &FEATURES_RESPONSE_PEAK,
        "geotiff_decode" => &GEOTIFF_DECODE_PEAK,
        "zarr_read" => &ZARR_READ_PEAK,
        "netcdf_read" => &NETCDF_READ_PEAK,
        "pvol_read" => &PVOL_READ_PEAK,
        "satellite_read" => &SATELLITE_READ_PEAK,
        "station_grid_compute" => &STATION_GRID_COMPUTE_PEAK,
        _ => return None,
    };
    Some(LazyLock::force(gauge))
}

/// Set each admission budget's `*_reserved_peak_bytes` to the most it held
/// at once since the previous scrape, which restarts its mark (#1307). Only
/// `/metrics` takes the marks: `/admin/cache-plan` and the plan's log block
/// refresh the other families, and a mark taken there would hide a burst
/// from the next scrape.
fn update_budget_peaks() {
    for (entry, peak) in ds_cache::plan::take_peaks() {
        if let Some(gauge) = budget_peak_gauge(entry.id) {
            gauge.set(peak.min(i64::MAX as u64) as i64);
        }
    }
}

/// Set `collection`'s `storage_bytes_read_total` series to the `bytes` its
/// `engine_type` engine has read from remote storage since it was built. A
/// rebuilt engine counts from 0 again, which Prometheus reads as a counter
/// reset. No series before the first byte, so local sources have none.
fn feed_storage_bytes(collection: &str, engine_type: &str, bytes: u64) {
    if bytes > 0 {
        let series = STORAGE_BYTES_READ.with_label_values(&[collection, engine_type]);
        series.reset();
        series.inc_by(bytes);
    }
}

static STORAGE_BYTES_READ: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let counter = IntCounterVec::new(
        Opts::new(
            "storage_bytes_read_total",
            "Total bytes read from storage by engine",
        ),
        &["collection", "engine_type"],
    )
    .unwrap();
    per_collection(counter)
});

// ---------------------------------------------------------------------------
// Health types
// ---------------------------------------------------------------------------

#[derive(Clone, Serialize)]
pub struct CollectionHealth {
    pub id: String,
    pub engine_type: String,
    pub status: CollectionStatus,
    /// Why the collection is not `Ready`. A `Failed` one's is the load error
    /// as logged, for the log and the authenticated reload's answer: it can
    /// name paths, hosts and buckets, so `/health` shows
    /// [`load_error_class`] of it instead (#586). Any other status's is
    /// shown to everyone as it is, so it never quotes an error.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// What the public `/health` says of a failed load's `error` (#586): one of
/// a fixed set of texts, told apart by the prefix `DataServerError`'s
/// `Display` gives its variants. Anything else is only `failed to load`, so
/// an unknown message is never shown.
fn load_error_class(error: &str) -> &'static str {
    match error.split_once(": ") {
        Some(("Config error", _)) => "invalid configuration",
        Some(("Data source unavailable", _)) => "source unavailable",
        Some(("Storage error" | "IO error", _)) => "source could not be read",
        _ => "failed to load",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CollectionStatus {
    Ready,
    Degraded,
    Failed,
    /// Configured, and the startup load has not built it yet (#317): it is
    /// served once built, every API answering for it as for an unknown
    /// collection until then. A reload never lists it.
    Loading,
}

// ---------------------------------------------------------------------------
// Shared server state for admin operations
// ---------------------------------------------------------------------------

pub struct ServerState {
    pub edr: Arc<ArcSwap<EdrState>>,
    pub features: Arc<ArcSwap<FeaturesState>>,
    /// MCP tool state, present only when `[mcp] enabled = true`. Derived from
    /// the Features registry rather than loaded separately — the tools read
    /// `FeatureEngine`s, so a second source would only be a way for the two
    /// to disagree after a reload.
    /// Present only when MCP was wired at boot. One field rather than two
    /// parallel `Option`s: the state and its guard must always exist
    /// together, and nothing in the type system was enforcing that.
    pub mcp: Option<McpWiring>,
    pub wms: Arc<ArcSwap<WmsState>>,
    pub maps: Arc<ArcSwap<MapsState>>,
    pub tiles: Arc<ArcSwap<TilesState>>,
    pub tiles_3d: Arc<ArcSwap<api_3dtiles::TilesState3d>>,
    /// [`LoadResult::served_by`] of the accepted load, which the shared
    /// root's collection pages read (`api_common::shared::CollectionServices`).
    pub served_by: Arc<ArcSwap<api_common::shared::ServedByMap>>,
    pub config_path: String,
    /// Last accepted config/styles, used by recovery without reading config files.
    pub accepted_load: RwLock<Option<Arc<AcceptedLoad>>>,
    /// Stops the server's own background loops at shutdown: the radar
    /// recovery loop and [`delivery_delay_loop`].
    pub recovery_shutdown: ds_poll::Shutdown,
    pub health: RwLock<Vec<CollectionHealth>>,
    pub geotiff_engines: RwLock<Vec<Arc<engine_geotiff::GeoTiffEngine>>>,
    pub querydata_engines: RwLock<Vec<Arc<engine_querydata::QueryDataEngine>>>,
    pub grib_engines: RwLock<Vec<Arc<engine_grib::GribEngine>>>,
    pub zarr_engines: RwLock<Vec<Arc<engine_zarr::ZarrEngine>>>,
    pub satellite_engines: RwLock<Vec<Arc<engine_satellite::SatelliteEngine>>>,
    pub netcdf_engines: RwLock<Vec<Arc<engine_netcdf::NetcdfEngine>>>,
    /// The parameters each NetCDF collection's layer styles were resolved
    /// for ([`LoadResult::netcdf_parameters`]).
    pub netcdf_parameters: RwLock<NetcdfParameters>,
    pub odim_engines: RwLock<Vec<Arc<engine_odim::OdimEngine>>>,
    pub odim_volume_engines: RwLock<Vec<Arc<engine_odim::PolarVolumeEngine>>>,
    /// The radar sites each PVOL source's collections were registered for
    /// ([`LoadResult::pvol_sites`]).
    pub pvol_sites: RwLock<PvolSites>,
    pub cap_engines: RwLock<Vec<Arc<engine_cap::CapEngine>>>,
    pub bufr_engines: RwLock<Vec<Arc<engine_bufr::BufrEngine>>>,
    pub postgis_engines: RwLock<Vec<Arc<engine_postgis::PostgisEngine>>>,
    pub nowcast_engines: RwLock<Vec<Arc<engine_nowcast::NowcastEngine>>>,
    pub station_grid_engines: RwLock<Vec<Arc<engine_station_grid::StationGridEngine>>>,
    pub period_engines: RwLock<Vec<Arc<engine_period::PeriodEngine>>>,
    /// Serializes reloads so they never race: whoever runs one holds this
    /// until it ends. An `Arc` so the HTTP handler can move an owned guard
    /// into the task running its reload, which outlives the request (#1402).
    pub reload_lock: Arc<tokio::sync::Mutex<()>>,
    /// The WCMP2 records WIS2-fed collections learned from their
    /// notifications (#1356): one for the process, in every load's
    /// `Discovery` and every CAP and BUFR engine, so reloads keep them.
    pub learned_records: Arc<ds_core::discovery::LearnedRecords>,
    /// Bearer token for admin endpoint authentication.
    /// If None, admin endpoints are disabled (return 403).
    pub admin_token: Option<String>,
    /// The budget of failed admin attempts (#1609), spent only by a request
    /// whose token did not match, so a stranger never spends the operator's.
    /// One for every `/admin` endpoint, kept across reloads.
    pub admin_failures: api_mcp::auth::RateLimiter,
    /// Fingerprint of the GLOBAL style-affecting config ([[colormaps]],
    /// [[style_bundles]], [[parameter_defaults]], colormaps_dir file bytes)
    /// at the last successful load. A reload whose fingerprint differs drops
    /// the rendered/meta-tile caches instead of reusing them — their keys
    /// carry no style content, so reusing them would serve the OLD colors
    /// for every already-cached tile (as verified live: edit palette →
    /// reload → X-Cache: HIT with stale pixels). Per-collection `[wms]`
    /// edits are NOT part of the fingerprint: they change that collection's
    /// `CollectionConfig`, so the incremental reload (#574) rebuilds the
    /// collection and evicts only its cache entries, keeping every other
    /// collection's warm. A spurious watcher reload leaves the fingerprint
    /// unchanged and keeps the warm caches (#202).
    pub style_fingerprint: std::sync::atomic::AtomicU64,
    /// Per-collection config of the last ACCEPTED load, keyed by collection
    /// id — the diff basis for incremental reload (#574). A rejected reload
    /// leaves it untouched, matching the untouched live registry.
    pub last_collections: RwLock<HashMap<String, CollectionConfig>>,
    /// Live poll-loop engines by collection id — the reuse pool the next
    /// incremental reload draws from (#574).
    pub engine_handles: RwLock<HashMap<String, EngineHandle>>,
    /// Live derived-parameter wrappers (#897, #948), keyed like
    /// [`LoadResult::wind_by_id`]: a reused engine keeps its wrapper.
    pub wind_handles: RwLock<WindHandles>,
    /// How late each collection's data arrives (#1389), observed by
    /// [`delivery_delay_loop`]; reloads keep it.
    pub delivery_delays: crate::delivery_delay::DeliveryDelays,
    /// The startup load while it runs (#317): every collection is built on
    /// its own and published once built ([`crate::startup`]).
    pub startup: crate::startup::StartupLoad,
    /// The last `/metrics` body, shared by scrapes close together (#1610).
    pub metrics_body: MetricsBody,
}

pub type AdminState = Arc<ServerState>;

// ---------------------------------------------------------------------------
// Collection loader (used by startup and reload)
// ---------------------------------------------------------------------------

pub struct LoadResult {
    pub edr_state: EdrState,
    pub features_state: FeaturesState,
    pub wms_state: WmsState,
    pub maps_state: MapsState,
    pub tiles_state: TilesState,
    pub tiles_3d_state: api_3dtiles::TilesState3d,
    /// What EDR, WMS and 3D Tiles serve of each collection id (#1228), for
    /// the shared root's collection pages ([`served_by`]).
    pub served_by: api_common::shared::ServedByMap,
    pub health: Vec<CollectionHealth>,
    pub geotiff_engines: Vec<Arc<engine_geotiff::GeoTiffEngine>>,
    pub querydata_engines: Vec<Arc<engine_querydata::QueryDataEngine>>,
    pub grib_engines: Vec<Arc<engine_grib::GribEngine>>,
    pub zarr_engines: Vec<Arc<engine_zarr::ZarrEngine>>,
    pub satellite_engines: Vec<Arc<engine_satellite::SatelliteEngine>>,
    pub netcdf_engines: Vec<Arc<engine_netcdf::NetcdfEngine>>,
    /// The parameters each NetCDF collection's layer styles were resolved
    /// for, by collection id. Its layers come from its files, which only
    /// the poll reads, so a fresh engine has none at load; the recovery loop
    /// registers the collection again once they differ
    /// ([`netcdf_registration_changed`]).
    pub netcdf_parameters: NetcdfParameters,
    pub odim_engines: Vec<Arc<engine_odim::OdimEngine>>,
    pub odim_volume_engines: Vec<Arc<engine_odim::PolarVolumeEngine>>,
    /// The radar sites each PVOL source registered a collection for, a
    /// site whose id collided with another collection included. A poll
    /// finds sites the load could not see; the recovery loop registers the
    /// source again once its catalog holds a site missing here
    /// ([`pvol_registration_changed`], #1462).
    pub pvol_sites: PvolSites,
    pub cap_engines: Vec<Arc<engine_cap::CapEngine>>,
    pub bufr_engines: Vec<Arc<engine_bufr::BufrEngine>>,
    pub postgis_engines: Vec<Arc<engine_postgis::PostgisEngine>>,
    pub nowcast_engines: Vec<Arc<engine_nowcast::NowcastEngine>>,
    nowcast_dependency_updates: Vec<engine_nowcast::engine::DependencyUpdate>,
    /// New sizes for the caches this load reuses, applied once it is
    /// accepted ([`Self::apply_cache_resizes`], #1311).
    cache_resizes: Vec<CacheResize>,
    pub station_grid_engines: Vec<Arc<engine_station_grid::StationGridEngine>>,
    pub period_engines: Vec<Arc<engine_period::PeriodEngine>>,
    /// Every successfully built (or reused) poll-loop engine, keyed by
    /// collection id — the reuse pool for the NEXT incremental reload (#574).
    pub engines_by_id: HashMap<String, EngineHandle>,
    /// Every derived-parameter wrapper (wind #897, geopotential height
    /// #948) by configured collection id, then by registered id (a GRIB
    /// source registers one per level family).
    pub wind_by_id: WindHandles,
}

/// A new size for a cache a reload reuses: the render caches, and a reused
/// engine's own caches when only their sizes changed, with that engine's
/// memory-plan entry (#1311). Staged like a nowcast's dependency update, so
/// a rejected reload leaves every live cache and the plan as they were.
type CacheResize = Box<dyn FnOnce() + Send>;

/// Derived-parameter wrappers by configured collection id, then registered
/// id. Named for wind, the first derivation.
pub type WindHandles = HashMap<String, HashMap<String, Arc<ds_core::derive::Derived>>>;

/// Parameters by NetCDF collection id ([`LoadResult::netcdf_parameters`]).
pub type NetcdfParameters = HashMap<String, Vec<ds_core::map_engine::ParameterInfo>>;

/// The radar sites a load registered per-site collections for, by PVOL
/// source (base) collection id, then by site `nod`
/// ([`LoadResult::pvol_sites`], #1462).
pub type PvolSites = HashMap<String, std::collections::BTreeMap<String, RegisteredSite>>;

/// What a radar site's per-site collection was registered with (#1462): a
/// recovery pass registers it again with these while the catalog no longer
/// holds the site, so its title and layer styles stay as they were.
#[derive(Clone, Debug, PartialEq)]
pub struct RegisteredSite {
    /// The site's place name, else its `nod`, as its collection's title
    /// names it.
    pub label: String,
    /// The quantities its layer styles were resolved for.
    pub parameters: Vec<ds_core::map_engine::ParameterInfo>,
    /// Its place in the source's `[odim] max_sites` (#1619), held as long as
    /// the site is listed here, whichever APIs serve it.
    pub slot: Arc<engine_odim::SiteSlot>,
}

impl LoadResult {
    /// Staging a load must not mutate live engines: call only after the reload
    /// is accepted, before rotating dependency poll loops. Startup has no updates.
    fn apply_nowcast_dependency_updates(&mut self) {
        for update in self.nowcast_dependency_updates.drain(..) {
            update.apply();
        }
    }

    /// Give the caches this load reused their new sizes (#1311). Like the
    /// dependency updates, only after the reload is accepted: a shrink
    /// evicts from caches the live registry serves from. [`apply_load`]
    /// takes them and applies them after the per-collection eviction.
    #[cfg(test)]
    fn apply_cache_resizes(&mut self) {
        apply_cache_resizes(std::mem::take(&mut self.cache_resizes));
    }
}

/// Run staged [`CacheResize`]s, in the order the load staged them, and
/// count each size they change in `cache_plan_changes_total` (#1315).
fn apply_cache_resizes(resizes: Vec<CacheResize>) {
    if resizes.is_empty() {
        return;
    }
    let changes = crate::memory_plan::counting_resizes(|| {
        for resize in resizes {
            resize();
        }
    });
    // A GRIB or GeoTIFF engine logs its own; the render caches do not.
    for ((_, id, scope), from, to) in changes {
        if scope == ds_cache::plan::Scope::Process {
            info!(
                "{id}: resized from {} to {} by its setting, in place",
                crate::cache_plan::mib(from),
                crate::cache_plan::mib(to)
            );
        }
    }
}

/// Stage the count of a render cache a reload builds anew at another size
/// than the live one's (#1315): `counting_resizes` reads the plan
/// registry, which does not list the new cache until the reload registers
/// it.
fn count_rebuilt(
    cache_resizes: &mut Vec<CacheResize>,
    id: &'static str,
    live: Option<u64>,
    mb: u64,
) {
    if let Some(from) = live.filter(|&bytes| bytes != mb.saturating_mul(ds_cache::MIB)) {
        cache_resizes.push(Box::new(move || {
            info!(
                "{id}: rebuilt at {mb} MiB by its setting, from {}",
                crate::cache_plan::mib(from)
            );
            crate::memory_plan::count_change(id);
        }));
    }
}

/// Render caches carried across a reload so a config reload **preserves** the
/// warm cache instead of rebuilding it empty. Rebuilding on every reload dumps
/// a fully-warmed meta-tile cache (multiple GB) and forces a cold re-warm — and
/// a spurious `collections_dir` watcher event could trigger that repeatedly,
/// tanking render latency. `Default` (all `None`, used at startup) builds fresh;
/// [`do_reload`] passes the live caches to reuse.
#[derive(Default)]
pub struct ReusableCaches {
    pub rendered: Option<Arc<ds_render::RenderedCache>>,
    pub tile: Option<Arc<ds_render::MetaTileCache>>,
    pub vector: Option<Arc<ds_mvt::VectorTileCache>>,
    /// The caches whose size the memory plan sets (#1312).
    pub plan_sized: PlanSized,
}

/// The render caches whose size the memory plan sets: when it applies its
/// sizes (`[memory] mode = "auto"` with a total,
/// [`AcceptedLoad::plans_sizes`]), those no setting pins. A reload reuses
/// each one as it is, stages no resize, and leaves its size to the plan
/// fitted after the reload, which shrinks a warm cache by at most a quarter
/// (#1312).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PlanSized {
    pub rendered: bool,
    pub tile: bool,
    pub vector: bool,
}

impl PlanSized {
    /// What `config` leaves to the plan.
    fn of(config: &AcceptedLoad) -> Self {
        Self::of_sizes(config.render_cache_sizes(), config.plans_sizes())
    }

    /// What `sizes` leave to the plan, when it applies its sizes
    /// (`plans_sizes`): nothing when it does not, so a reload resizes
    /// every render cache to its config's size itself.
    fn of_sizes(sizes: &crate::memory_caches::RenderCacheSizes, plans_sizes: bool) -> Self {
        if !plans_sizes {
            return Self::default();
        }
        let unpinned = |source| !ds_cache::plan::grant::pinned(source);
        PlanSized {
            rendered: unpinned(&sizes.rendered.source),
            tile: unpinned(&sizes.metatile.source),
            vector: unpinned(&sizes.vector_tile.source),
        }
    }
}

/// The vector-tile (MVT) cache's size unless `[memory.caches] vector_tile`
/// sets it (#1313).
pub(crate) const VECTOR_TILE_CACHE_MB: u64 = 128;

/// A live engine, keyed by collection id in [`LoadResult::engines_by_id`] /
/// [`ServerState::engine_handles`], so an incremental reload (#574) can hand
/// unchanged collections' engines back to [`load_collections`] for reuse.
///
/// Explicit reloads rebuild CSV/GeoJSON because they have no poll loop.
/// Recovery also retains their handles so retrying a radar cannot reload
/// unrelated static files or reset a nowcast that depends on them.
#[derive(Clone)]
pub enum EngineHandle {
    Csv(Arc<engine_csv::CsvEngine>),
    Geojson(Arc<engine_geojson::GeoJsonEngine>),
    Geotiff(Arc<engine_geotiff::GeoTiffEngine>),
    QueryData(Arc<engine_querydata::QueryDataEngine>),
    Grib(Arc<engine_grib::GribEngine>),
    Zarr(Arc<engine_zarr::ZarrEngine>),
    Satellite(Arc<engine_satellite::SatelliteEngine>),
    Netcdf(Arc<engine_netcdf::NetcdfEngine>),
    Odim(Arc<engine_odim::OdimEngine>),
    OdimVolume(Arc<engine_odim::PolarVolumeEngine>),
    Cap(Arc<engine_cap::CapEngine>),
    Bufr(Arc<engine_bufr::BufrEngine>),
    Postgis(Arc<engine_postgis::PostgisEngine>),
    Nowcast(Arc<engine_nowcast::NowcastEngine>),
    StationGrid(Arc<engine_station_grid::StationGridEngine>),
    Period(Arc<engine_period::PeriodEngine>),
}

impl EngineHandle {
    /// The station collection a station-grid collection may grid (#1082):
    /// the `EdrEngine` of a CSV, BUFR or PostGIS stations collection,
    /// whichever APIs it lists. `None` for every other engine.
    fn station_source(&self) -> Option<Arc<dyn ds_core::edr_engine::EdrEngine>> {
        match self {
            Self::Csv(e) => Some(e.clone()),
            Self::Bufr(e) => Some(e.clone()),
            Self::Postgis(e) if e.config().events().is_none() => Some(e.clone()),
            _ => None,
        }
    }

    /// The raster a station grid may read its terrain or land/sea mask from
    /// (#1206): a non-derived gridded collection's `MapEngine`, whichever
    /// APIs it lists. `None` for station, vector, polar-volume and derived
    /// engines.
    fn raster_source(&self) -> Option<Arc<dyn ds_core::map_engine::MapEngine>> {
        match self {
            Self::Geotiff(e) => Some(e.clone()),
            Self::QueryData(e) => Some(e.clone()),
            Self::Grib(e) => Some(e.clone()),
            Self::Zarr(e) => Some(e.clone()),
            Self::Satellite(e) => Some(e.clone()),
            Self::Netcdf(e) => Some(e.clone()),
            Self::Odim(e) => Some(e.clone()),
            _ => None,
        }
    }

    /// The `FeatureEngine` that serves this collection's EDR `items` query
    /// (#928): the engine behind its `EdrEngine`, for the engines that
    /// implement both over one collection. `None` for engines without
    /// features or without EDR, and where the features are another resource:
    /// a PVOL network's site inventory (its EDR collections are per-site
    /// views), the PostGIS events shape, whose features page by cursor and
    /// read the table per request (#503) where EDR `items` pages by offset
    /// on the EDR executor, so they are served by Features `/items` only,
    /// and a station grid's leave-one-out residuals, which describe its
    /// analysis rather than the gridded data EDR serves (#1206).
    fn edr_items_engine(&self) -> Option<Arc<dyn ds_core::feature_engine::FeatureEngine>> {
        match self {
            Self::Csv(e) => Some(e.clone()),
            Self::Bufr(e) => Some(e.clone()),
            Self::Nowcast(e) => Some(e.clone()),
            Self::Postgis(e) if e.config().events().is_none() => Some(e.clone()),
            Self::Postgis(_)
            | Self::OdimVolume(_)
            | Self::Cap(_)
            | Self::Geojson(_)
            | Self::Geotiff(_)
            | Self::QueryData(_)
            | Self::Grib(_)
            | Self::Zarr(_)
            | Self::Satellite(_)
            | Self::Netcdf(_)
            | Self::Odim(_)
            | Self::StationGrid(_)
            | Self::Period(_) => None,
        }
    }

    /// The gridded observations a period collection may summarise (#1379):
    /// a non-derived raster collection's `MapEngine`, or a station grid's,
    /// whichever APIs it lists. `None` for station, vector, polar-volume,
    /// nowcast and period engines; a forecast raster is refused by the
    /// period engine itself, and an ODIM composite by the fourth load pass
    /// (it serves undetect as nodata).
    fn period_source(&self) -> Option<Arc<dyn ds_core::map_engine::MapEngine>> {
        match self {
            Self::StationGrid(e) => Some(e.clone()),
            other => other.raster_source(),
        }
    }
}

/// The collections a station grid's corrections read (#1206), among the
/// engines built so far: its terrain and land/sea mask, non-derived raster
/// collections named by id, and its source's station inventory. A missing,
/// derived or non-raster collection fails the grid.
fn station_grid_auxiliary(
    grid: &ds_core::config::StationGridConfig,
    engines: &dyn Fn(&str) -> Option<EngineHandle>,
    collections: &[CollectionConfig],
) -> Result<engine_station_grid::Auxiliary, String> {
    let raster = |key: &str,
                  id: Option<&String>|
     -> Result<Option<Arc<dyn ds_core::map_engine::MapEngine>>, String> {
        let Some(id) = id else {
            return Ok(None);
        };
        if let Some(engine) = engines(id).as_ref().and_then(EngineHandle::raster_source) {
            return Ok(Some(engine));
        }
        Err(match collections.iter().find(|c| &c.id == id) {
            None => format!("{key} '{id}' not found (it must be defined in the same config)"),
            Some(c) if matches!(c.engine_type.as_str(), "nowcast" | "station-grid") => format!(
                "{key} '{id}' is a derived {} collection; it must be a non-derived raster \
                 collection",
                c.engine_type
            ),
            Some(c) if engines(id).is_some() => format!(
                "{key} '{id}' is a {} collection, not a raster map collection (geotiff, grib, \
                 zarr, netcdf, querydata, satellite or odim)",
                c.engine_type
            ),
            Some(_) => format!("{key} '{id}' failed to load"),
        })
    };
    Ok(engine_station_grid::Auxiliary {
        elevation: raster("elevation_source", grid.elevation_source.as_ref())?,
        land_mask: raster("land_mask_source", grid.land_mask_source.as_ref())?,
        stations: engines(&grid.source)
            .as_ref()
            .and_then(EngineHandle::edr_items_engine),
    })
}

/// Live engines an incremental reload may reuse, keyed by collection id.
/// [`do_reload`] populates it with exactly the collections
/// [`reusable_collections`] deemed unchanged; [`load_collections`] takes an
/// entry instead of rebuilding when the id and engine type match. `Default`
/// (empty, used at startup and in tests) rebuilds everything.
#[derive(Default)]
pub struct EngineReuse {
    pub engines: HashMap<String, EngineHandle>,
    /// The derived-parameter wrappers of those engines (#897, #948). A
    /// reused engine keeps them: the registered `Arc` stays the same (a
    /// nowcast's source identity), and the once-per-candidate load log is
    /// not repeated.
    pub wind: WindHandles,
    /// `[memory] mode = "auto"` (#1312): a reused GRIB or GeoTIFF engine
    /// takes the sizes its config pins, and each other cache keeps its
    /// live size for the plan fitted after the reload to move.
    pub plan_sized: bool,
    /// The radar sites the live registry holds for those engines' PVOL
    /// sources. A recovery pass fills it (#1462): a reused source then
    /// registers each of them again, as it was registered, even when its
    /// catalog no longer holds the site, so the pass adds sites and never
    /// drops one. Empty for an explicit reload, which registers the sites
    /// the catalog holds.
    pub pvol_sites: PvolSites,
}

macro_rules! reuse_take {
    ($fn_name:ident, $variant:ident, $ty:ty) => {
        fn $fn_name(&mut self, id: &str) -> Option<Arc<$ty>> {
            if matches!(self.engines.get(id), Some(EngineHandle::$variant(_))) {
                if let Some(EngineHandle::$variant(e)) = self.engines.remove(id) {
                    return Some(e);
                }
            }
            None
        }
    };
}

impl EngineReuse {
    reuse_take!(take_csv, Csv, engine_csv::CsvEngine);
    reuse_take!(take_geojson, Geojson, engine_geojson::GeoJsonEngine);
    reuse_take!(take_geotiff, Geotiff, engine_geotiff::GeoTiffEngine);
    reuse_take!(take_querydata, QueryData, engine_querydata::QueryDataEngine);
    reuse_take!(take_grib, Grib, engine_grib::GribEngine);
    reuse_take!(take_zarr, Zarr, engine_zarr::ZarrEngine);
    reuse_take!(take_satellite, Satellite, engine_satellite::SatelliteEngine);
    reuse_take!(take_netcdf, Netcdf, engine_netcdf::NetcdfEngine);
    reuse_take!(take_odim, Odim, engine_odim::OdimEngine);
    reuse_take!(take_odim_volume, OdimVolume, engine_odim::PolarVolumeEngine);
    reuse_take!(take_cap, Cap, engine_cap::CapEngine);
    reuse_take!(take_bufr, Bufr, engine_bufr::BufrEngine);
    reuse_take!(take_postgis, Postgis, engine_postgis::PostgisEngine);
    reuse_take!(take_nowcast, Nowcast, engine_nowcast::NowcastEngine);
    reuse_take!(
        take_station_grid,
        StationGrid,
        engine_station_grid::StationGridEngine
    );
    reuse_take!(take_period, Period, engine_period::PeriodEngine);
}

/// Decide which collections of the NEW config may reuse their live engine
/// (#574): the collection's full `CollectionConfig` is unchanged (derived
/// `PartialEq` — any field difference, including `[wms]`, forces a rebuild)
/// AND a live engine exists for it. A GRIB or GeoTIFF collection whose
/// config changed only in its cache sizes counts as unchanged when its live
/// engine can take the new sizes in place ([`cache_sizes_only`], #1311):
/// [`load_collections`] stages them for the accepted reload. Derived nowcast collections additionally
/// require their raster `source` to be reusable: equal geometry alone cannot
/// establish a rebuilt source's provenance. Auxiliary joins are revalidated
/// against the new registries, then rebound atomically on accepted reloads.
/// `csv`/`geojson` never reuse (no poll loop; see [`EngineHandle`]).
///
/// Two deliberate edges of the equality basis:
/// - Values resolved from env vars (the postgis DSN) are NOT re-compared: a
///   process's environment cannot change after exec, so `resolve()` on a
///   reload always yields what it yielded at the last build — rotating a
///   DB credential has always required a process restart, before and after
///   #574.
/// - A config that sets an `f64` field to TOML `nan` compares unequal to
///   itself, so that collection falls back to rebuild-on-every-reload —
///   the pre-#574 behavior, correct but slow. NaN in min/max/color stops
///   is meaningless for styling; don't do that.
pub(crate) fn reusable_collections(
    old: &HashMap<String, CollectionConfig>,
    new: &[CollectionConfig],
    live: &HashMap<String, EngineHandle>,
) -> std::collections::HashSet<String> {
    let unchanged = |c: &CollectionConfig| {
        old.get(&c.id)
            .is_some_and(|o| o == c || cache_sizes_only(o, c, live.get(&c.id)))
            && live.contains_key(&c.id)
    };
    let base: std::collections::HashSet<String> = new
        .iter()
        .filter(|c| {
            !matches!(
                c.engine_type.as_str(),
                "nowcast" | "csv" | "geojson" | "station-grid" | "period"
            )
        })
        .filter(|c| unchanged(c))
        .map(|c| c.id.clone())
        .collect();
    let mut out = base.clone();
    for c in new.iter().filter(|c| c.engine_type == "nowcast") {
        if !unchanged(c) {
            continue;
        }
        let Some(nc) = c.nowcast.as_ref() else {
            continue;
        };
        // Only raster provenance gates reuse. Auxiliary references are staged
        // after validating ALL named dependencies against the new base registries.
        if base.contains(&nc.source) {
            out.insert(c.id.clone());
        }
    }
    // A station grid keeps its engine only with its station source's, and
    // its terrain's and mask's (#1206): a rebuilt one (a CSV always is) is a
    // new `Arc` the grid must read.
    for c in new.iter().filter(|c| c.engine_type == "station-grid") {
        if unchanged(c)
            && c.station_grid.as_ref().is_some_and(|g| {
                base.contains(&g.source)
                    && [&g.elevation_source, &g.land_mask_source]
                        .into_iter()
                        .flatten()
                        .all(|id| base.contains(id))
            })
        {
            out.insert(c.id.clone());
        }
    }
    // A period collection holds its source's `Arc` and the windows summed
    // from it (#1379): it keeps them only with its source's engine, a base
    // raster or a reused station grid.
    for c in new.iter().filter(|c| c.engine_type == "period") {
        if unchanged(c) && c.period.as_ref().is_some_and(|p| out.contains(&p.source)) {
            out.insert(c.id.clone());
        }
    }
    out
}

/// Whether `new` differs from `old` only in the sizes of the caches its
/// live engine owns, and that engine can take them in place (#1311): GRIB's
/// `grid_cache_mb`, `message_cache_mb` and `point_index_cache_mb`, GeoTIFF's
/// `tile_cache_mb`. The engine is then reused with its caches warm, rather
/// than built anew with them empty. A cache turned on or off, or one that
/// would not keep behaving as a cache built at its new size, still rebuilds.
fn cache_sizes_only(
    old: &CollectionConfig,
    new: &CollectionConfig,
    live: Option<&EngineHandle>,
) -> bool {
    let in_place = match (live, new.grib.as_ref(), new.geotiff.as_ref()) {
        (Some(EngineHandle::Grib(engine)), Some(config), _) => {
            engine.resizes_caches_in_place(config)
        }
        (Some(EngineHandle::Geotiff(engine)), _, Some(config)) => {
            engine.resizes_caches_in_place(config)
        }
        _ => false,
    };
    in_place && without_cache_sizes(old) == without_cache_sizes(new)
}

/// `config` with the cache sizes [`cache_sizes_only`] lets a live engine
/// take in place cleared.
fn without_cache_sizes(config: &CollectionConfig) -> CollectionConfig {
    let mut config = config.clone();
    if let Some(grib) = config.grib.as_mut() {
        grib.grid_cache_mb = None;
        grib.message_cache_mb = None;
        grib.point_index_cache_mb = None;
    }
    if let Some(geotiff) = config.geotiff.as_mut() {
        geotiff.tile_cache_mb = None;
    }
    config
}

/// MCP state plus the guard that protects it.
pub struct McpWiring {
    pub state: Arc<ArcSwap<api_mcp::McpState>>,
    /// The guard for `/mcp`, so a reload can disable it. The route is nested
    /// once at boot; without this handle, turning MCP off in config would
    /// leave the endpoint live until the process restarted.
    pub auth: Arc<api_mcp::McpAuth>,
}

/// Project the Features registry into MCP tool state.
pub fn mcp_state_from(features: &FeaturesState) -> api_mcp::McpState {
    api_mcp::McpState {
        engines: features.engines.clone(),
        collections: features.collections.clone(),
    }
}

/// Fix the process-wide render slot count from `[server] render_concurrency`
/// (#209). Boot calls this before the first [`load_collections`], the first
/// reader of `ds_executor::RENDER_SLOTS`; a reload cannot resize the slots.
pub fn init_render_concurrency(configured: Option<usize>) -> Result<usize, String> {
    let source = match configured {
        Some(slots) => {
            ds_executor::set_render_concurrency(slots).map_err(|live| {
                format!(
                    "[server] render_concurrency = {slots} arrived after the render \
                     slots were already sized to {live}"
                )
            })?;
            "[server] render_concurrency"
        }
        None => "default: 2× available CPUs, min 8",
    };
    let slots = ds_executor::render_concurrency();
    info!("Render concurrency: {slots} ({source}; restart to change)");
    Ok(slots)
}

/// A reload re-reads `[server] render_concurrency` but cannot resize the live
/// slots: the restart warning to log when the reloaded value differs.
fn render_concurrency_reload_warning(configured: Option<usize>) -> Option<String> {
    let wanted = configured.unwrap_or_else(ds_executor::default_render_concurrency);
    let live = ds_executor::render_concurrency();
    (wanted != live).then(|| {
        format!(
            "[server] render_concurrency now resolves to {wanted}, but a reload \
             cannot resize the {live} live render slots; restart to apply"
        )
    })
}

/// `[server] ops_listen` as the config file had it at boot (#586), unless
/// `--ops-listen` overrode it: a reload then changes nothing a restart would.
static BOOT_OPS_LISTEN: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();

/// Record the config file's `[server] ops_listen` the listener was bound
/// from, for [`ops_listen_reload_warning`].
pub fn init_ops_listen(configured: Option<String>) {
    let _ = BOOT_OPS_LISTEN.set(configured);
}

/// A reload re-reads `[server] ops_listen` but cannot move the listener: the
/// restart warning to log when the reloaded value differs from the one at
/// boot.
fn ops_listen_reload_warning(live: Option<&str>, wanted: Option<&str>) -> Option<String> {
    (live != wanted).then(|| {
        let show = |a: Option<&str>| a.map_or_else(|| "unset".to_string(), |a| format!("'{a}'"));
        format!(
            "[server] ops_listen is now {}, but a reload cannot move the live listener ({}); \
             restart to apply",
            show(wanted),
            show(live)
        )
    })
}

/// The engine state store (#1000), fixed at boot by [`init_state_store`]:
/// the `[server] state_dir` it was built from and the store itself. Unset
/// (tests, a config without it) means no engine persistence.
struct StateBackend {
    dir: Option<std::path::PathBuf>,
    store: Option<Arc<dyn ds_core::state::StateStore>>,
}

static STATE: std::sync::OnceLock<StateBackend> = std::sync::OnceLock::new();

/// Temp files a crash mid-save left in the state directory are removed at
/// boot once they are this old (a live save never is).
const STATE_STALE_TEMP_AGE: std::time::Duration = std::time::Duration::from_secs(3600);

/// Build the process-wide engine state store (#1000): today the file
/// backend over `[server] state_dir`. Another backend would be chosen here,
/// by a `[server]` key of its own; engines only ever see the
/// `Arc<dyn StateStore>` that [`state_store`] hands out. Boot calls this
/// before the first [`load_collections`]; a reload cannot replace it (the
/// engines it would rebuild could not restore what the live ones wrote
/// elsewhere). A directory that cannot be created is a WARN, not a boot
/// failure: persistence is best effort, and each failed write warns again
/// (rate-limited).
pub fn init_state_store(dir: Option<std::path::PathBuf>) {
    let store = dir.as_ref().map(|d| {
        let file = ds_core::state::FileStateStore::new(d);
        match file.prepare(STATE_STALE_TEMP_AGE) {
            Ok(removed) => info!(
                "State directory: {} (engine snapshots; restart to change){}",
                d.display(),
                if removed > 0 {
                    format!(", removed {removed} stale temp file(s)")
                } else {
                    String::new()
                }
            ),
            Err(e) => tracing::warn!(
                "[server] state_dir '{}' cannot be created: {e} — snapshot writes will \
                 fail until it is writable",
                d.display()
            ),
        }
        Arc::new(file) as Arc<dyn ds_core::state::StateStore>
    });
    if STATE.set(StateBackend { dir, store }).is_err() {
        tracing::warn!("[server] state store was already initialised; keeping the first one");
    }
}

/// The boot-time engine state store, if any.
pub(crate) fn state_store() -> Option<Arc<dyn ds_core::state::StateStore>> {
    STATE.get().and_then(|s| s.store.clone())
}

/// The boot-time `[server] state_dir`, if any.
fn state_dir() -> Option<&'static std::path::Path> {
    STATE.get().and_then(|s| s.dir.as_deref())
}

/// A reload re-reads `[server] state_dir` but cannot move it: the restart
/// warning to log when the reloaded value differs from the live one.
fn state_dir_reload_warning(
    live: Option<&std::path::Path>,
    wanted: Option<&std::path::Path>,
) -> Option<String> {
    (live != wanted).then(|| {
        let show = |d: Option<&std::path::Path>| {
            d.map_or_else(|| "unset".to_string(), |d| format!("'{}'", d.display()))
        };
        format!(
            "[server] state_dir now resolves to {}, but a reload cannot move the live state \
             directory ({}); restart to apply",
            show(wanted),
            show(live)
        )
    })
}

/// The page of a per-site radar collection, as a path below the base URL:
/// for its 3D Tiles collection (#1137) and for the site's feature in the
/// network's site inventory (#1143). On the shared OGC API root (mounted at
/// the server root, `SharedApi::new("")` in `main.rs`) when Maps or Tiles
/// serve the collection, else EDR's. `None` when neither does: WMS has no
/// collection page, and a PVOL site never enters the Features registry.
fn volume_collection_page(id: &str, shared_root: bool, edr: bool) -> Option<String> {
    let mount = if shared_root {
        ""
    } else if edr {
        api_common::mounts::EDR
    } else {
        return None;
    };
    Some(api_common::collection_url(mount, id))
}

/// Whether `engine_type` builds a derived collection, over another
/// collection's engine, and which load pass builds it (#317): 0 for a base
/// engine, then nowcast, station grid and period products, in the order
/// [`load_collections`] builds them. A derived collection sees the engines
/// of lower passes only; the startup load waits for exactly those.
pub(crate) fn load_pass(engine_type: &str) -> u8 {
    match engine_type {
        "nowcast" => 1,
        "station-grid" => 2,
        "period" => 3,
        _ => 0,
    }
}

/// Why a configured collection whose id is already registered fails
/// (#317): a radar site `{base}-{nod}` took it first, which one load and
/// the startup load decide alike (the collection registered first, by load
/// pass then declaration, keeps an id). Names the site's network.
pub(crate) fn id_taken_error(id: &str, pvol_sites: &PvolSites) -> String {
    let site = pvol_sites.iter().find_map(|(base, sites)| {
        sites
            .keys()
            .find(|nod| id.strip_prefix(base.as_str()) == Some(&format!("-{nod}")))
            .map(|nod| (base, nod))
    });
    match site {
        Some((base, nod)) => {
            format!("id collides with radar site '{nod}' of network '{base}', registered first")
        }
        None => "id collides with an already-registered collection".into(),
    }
}

/// The engines earlier loads of one startup built (#317), which a derived
/// collection loaded on its own reads as [`load_collections`] reads the
/// engines its earlier passes built: [`LoadScope::built`].
#[derive(Clone, Default)]
pub(crate) struct BuiltSources {
    /// Every engine built, by collection id ([`LoadResult::engines_by_id`]):
    /// station-grid and period sources, a station grid's terrain, mask and
    /// station inventory, a nowcast's lightning and radar sources.
    pub engines: HashMap<String, EngineHandle>,
    /// The engines the map APIs registered for non-derived collections, by
    /// registered id (a GRIB level view, a radar site): what a nowcast may
    /// extrapolate. Never a derived collection's, so a nowcast wraps no
    /// nowcast, station grid or period product, as in one load.
    pub rasters: HashMap<String, Arc<dyn ds_core::map_engine::MapEngine>>,
    /// The Features engines of non-derived collections: a nowcast's impact
    /// areas.
    pub features: HashMap<String, Arc<dyn ds_core::feature_engine::FeatureEngine>>,
}

impl BuiltSources {
    /// Add what `part`, the load of `collection`, built.
    pub(crate) fn add(&mut self, collection: &CollectionConfig, part: &LoadResult) {
        self.engines.extend(
            part.engines_by_id
                .iter()
                .map(|(id, engine)| (id.clone(), engine.clone())),
        );
        if load_pass(&collection.engine_type) > 0 {
            return;
        }
        for engines in [
            &part.wms_state.engines,
            &part.maps_state.engines,
            &part.tiles_state.map_engines,
        ] {
            self.rasters.extend(
                engines
                    .iter()
                    .map(|(id, engine)| (id.clone(), engine.clone())),
            );
        }
        self.features.extend(
            part.features_state
                .engines
                .iter()
                .map(|(id, engine)| (id.clone(), engine.clone())),
        );
    }
}

/// What a load sees beyond the collections it builds (#317). The startup
/// load builds each collection on its own ([`load_for_startup`]), and a
/// derived collection's sources then come from earlier loads; one
/// [`load_collections`] call builds them all and sees only itself.
#[derive(Clone, Copy)]
pub(crate) struct LoadScope<'a> {
    /// Every collection of the accepted config: the names a derived
    /// collection's errors check its sources against ("not found", "is a
    /// derived collection", "failed to load").
    pub all: &'a [CollectionConfig],
    /// Engines earlier loads built.
    pub built: &'a BuiltSources,
    /// The PostGIS pools every load of one startup shares, so collections on
    /// one DSN share one pool, as they do in one load. `None`: this load's
    /// own registry.
    pub pools: Option<&'a Mutex<engine_postgis::pool::PoolRegistry>>,
}

#[allow(clippy::too_many_arguments)] // config + style inputs + the two reload reuse pools are all distinct concerns
pub fn load_collections(
    style_ctx: &ds_render::StyleContext,
    collections: &[CollectionConfig],
    style_bundles: &[StyleBundle],
    base_url: &str,
    trust_proxy_headers: ds_core::proxy::TrustedProxyHeaders,
    discovery: &ds_core::discovery::Discovery,
    render_caches: crate::memory_caches::RenderCacheSizes,
    reuse: ReusableCaches,
    engine_reuse: EngineReuse,
) -> LoadResult {
    load_collections_scoped(
        style_ctx,
        collections,
        style_bundles,
        base_url,
        trust_proxy_headers,
        discovery,
        render_caches,
        reuse,
        engine_reuse,
        LoadScope {
            all: collections,
            built: &BuiltSources::default(),
            pools: None,
        },
    )
}

/// [`load_collections`] building `collections` within `scope` (#317).
#[allow(clippy::too_many_arguments)] // as `load_collections`, plus the scope
fn load_collections_scoped(
    style_ctx: &ds_render::StyleContext,
    collections: &[CollectionConfig],
    style_bundles: &[StyleBundle],
    base_url: &str,
    trust_proxy_headers: ds_core::proxy::TrustedProxyHeaders,
    discovery: &ds_core::discovery::Discovery,
    render_caches: crate::memory_caches::RenderCacheSizes,
    reuse: ReusableCaches,
    mut engine_reuse: EngineReuse,
    scope: LoadScope<'_>,
) -> LoadResult {
    let plan_sized = engine_reuse.plan_sized;
    let bundle_index: HashMap<&str, &StyleBundle> =
        style_bundles.iter().map(|b| (b.id.as_str(), b)).collect();
    // The single config→style resolution path (phase 2 of the styling
    // revamp): every API's style map is resolved through the caller's
    // StyleContext (built-ins + user [[colormaps]]), computed once per
    // collection and shared via `styles_cache`.
    let mut styles_cache: HashMap<String, HashMap<String, HashMap<String, ds_render::StyleInfo>>> =
        HashMap::new();
    let mut edr_engines: HashMap<String, Arc<dyn ds_core::edr_engine::EdrEngine>> = HashMap::new();
    let mut edr_collections: HashMap<String, CollectionConfig> = HashMap::new();
    let mut edr_styles: HashMap<String, HashMap<String, ds_render::StyleInfo>> = HashMap::new();
    let mut feature_engines: HashMap<String, Arc<dyn ds_core::feature_engine::FeatureEngine>> =
        HashMap::new();
    let mut feature_collections: HashMap<String, CollectionConfig> = HashMap::new();
    let mut map_engines: HashMap<String, Arc<dyn ds_core::map_engine::MapEngine>> = HashMap::new();
    // The EDR engines answering WMS GetFeatureInfo (#1064), for every WMS
    // collection whose engine answers position queries, whether or not it
    // lists `edr`.
    let mut wms_point_engines: HashMap<String, Arc<dyn ds_core::edr_engine::EdrEngine>> =
        HashMap::new();
    let mut map_collections: HashMap<String, CollectionConfig> = HashMap::new();
    let mut map_styles: HashMap<String, HashMap<String, ds_render::StyleInfo>> = HashMap::new();
    let mut maps_engines: HashMap<String, Arc<dyn ds_core::map_engine::MapEngine>> = HashMap::new();
    let mut maps_collections: HashMap<String, CollectionConfig> = HashMap::new();
    let mut maps_styles: HashMap<String, HashMap<String, ds_render::StyleInfo>> = HashMap::new();
    let mut tiles_engines: HashMap<String, Arc<dyn ds_core::map_engine::MapEngine>> =
        HashMap::new();
    let mut tiles_collections: HashMap<String, CollectionConfig> = HashMap::new();
    let mut tiles_styles: HashMap<String, HashMap<String, ds_render::StyleInfo>> = HashMap::new();
    // Vector-tile sources: collections with `apis = [..., "tiles"]` whose
    // engine implements `FeatureEngine` end up here, keyed by collection id.
    // Independent of `tiles_engines` (raster), so a collection can serve one,
    // the other, or both.
    let mut tiles_feature_engines: HashMap<
        String,
        Arc<dyn ds_core::feature_engine::FeatureEngine>,
    > = HashMap::new();
    let mut tiles_feature_collections: HashMap<String, CollectionConfig> = HashMap::new();
    // 3D Tiles sources: collections with `apis = [..., "3dtiles"]` whose engine
    // implements `VolumeEngine`, keyed by collection id.
    let mut volume_engines: HashMap<String, Arc<dyn ds_core::volume::VolumeEngine>> =
        HashMap::new();
    let mut volume_collections: HashMap<String, CollectionConfig> = HashMap::new();
    // How each 3D Tiles quantity is drawn: its parameter layer's default
    // style, keyed by collection id (#1137).
    let mut volume_quantity_styles: HashMap<String, api_3dtiles::QuantityStyles> = HashMap::new();
    // Each 3D Tiles collection's HTML page in another API (#1137).
    let mut volume_collection_pages: HashMap<String, String> = HashMap::new();
    // Pages of the collections a feature links to as related (#1143).
    let mut feature_collection_pages: HashMap<String, String> = HashMap::new();
    let mut geotiff_engines: Vec<Arc<engine_geotiff::GeoTiffEngine>> = Vec::new();
    let mut querydata_engines: Vec<Arc<engine_querydata::QueryDataEngine>> = Vec::new();
    let mut grib_engines: Vec<Arc<engine_grib::GribEngine>> = Vec::new();
    let mut zarr_engines: Vec<Arc<engine_zarr::ZarrEngine>> = Vec::new();
    let mut satellite_engines: Vec<Arc<engine_satellite::SatelliteEngine>> = Vec::new();
    let mut netcdf_engines: Vec<Arc<engine_netcdf::NetcdfEngine>> = Vec::new();
    let mut netcdf_parameters: NetcdfParameters = HashMap::new();
    let mut odim_engines: Vec<Arc<engine_odim::OdimEngine>> = Vec::new();
    let mut odim_volume_engines: Vec<Arc<engine_odim::PolarVolumeEngine>> = Vec::new();
    let mut pvol_sites: PvolSites = HashMap::new();
    let mut cap_engines: Vec<Arc<engine_cap::CapEngine>> = Vec::new();
    let mut bufr_engines: Vec<Arc<engine_bufr::BufrEngine>> = Vec::new();
    let mut postgis_engines: Vec<Arc<engine_postgis::PostgisEngine>> = Vec::new();
    let mut nowcast_engines: Vec<Arc<engine_nowcast::NowcastEngine>> = Vec::new();
    // Point-event sources (#549): events-shape postgis collections, keyed
    // by collection id — the nowcast second pass looks up its
    // `lightning_source` here.
    let mut event_sources: HashMap<String, Arc<dyn ds_core::events::EventSource>> = HashMap::new();
    // Derived collections wire in a second pass, after every base engine
    // exists (#522). Collected here during the main loop.
    let mut nowcast_pending: Vec<&CollectionConfig> = Vec::new();
    let mut station_grid_pending: Vec<&CollectionConfig> = Vec::new();
    let mut station_grid_engines: Vec<Arc<engine_station_grid::StationGridEngine>> = Vec::new();
    let mut period_pending: Vec<&CollectionConfig> = Vec::new();
    let mut period_engines: Vec<Arc<engine_period::PeriodEngine>> = Vec::new();
    // Pool registry is local to this load: collections sharing a DSN share a
    // pool via Arc<Pool>. Seed it with the pools of every REUSED postgis
    // engine (#574) so a rebuilt collection on a shared DSN joins the live
    // pool instead of opening a second one — without this, repeated
    // single-collection edits would ratchet DSN-sharing collections toward
    // one dedicated pool each, with no reload path left to re-coalesce.
    let mut pool_registry = engine_postgis::pool::PoolRegistry::new();
    for handle in engine_reuse.engines.values() {
        if let EngineHandle::Postgis(engine) = handle {
            if let Err(e) = pool_registry.seed(&engine.config().dsn, engine.pool().clone()) {
                // Seeding is an optimization; a failure only costs pool
                // sharing, never the collection.
                tracing::warn!(
                    "Collection '{}': could not seed pool registry from reused engine: {e}",
                    engine.collection_id()
                );
            }
        }
    }
    let mut health: Vec<CollectionHealth> = Vec::new();
    // Reuse pool for the NEXT reload: every poll-loop engine that made it
    // into this load, whether freshly built or taken from `engine_reuse`.
    let mut engines_by_id: HashMap<String, EngineHandle> = HashMap::new();
    let mut wind_by_id: WindHandles = HashMap::new();
    let mut nowcast_dependency_updates = Vec::new();
    let mut cache_resizes: Vec<CacheResize> = Vec::new();

    // A CSV or BUFR station collection's symbol layers (#1204), when
    // `station_map_wiring` turns them on: styles resolved on every load,
    // built or reused (a reload can change the styles alone), each
    // parameter layer's midpoint handed to the engine, and the engine
    // registered with each map API the collection lists. The PostGIS arm
    // does the same inline, next to its events layer.
    macro_rules! wire_station_layers {
        ($collection:expr, $engine:expr) => {{
            let collection: &CollectionConfig = $collection;
            let wiring = station_map_wiring(collection);
            if wiring.station_layers {
                use ds_core::map_engine::MapEngine as _;
                let layer_params = $engine.raster_info_shared().parameters.clone();
                let styles = collection_layer_styles(
                    style_ctx,
                    &mut styles_cache,
                    collection,
                    $engine.as_ref(),
                    &layer_params,
                    &bundle_index,
                );
                $engine.set_station_symbols(station_symbols(
                    &styles,
                    &collection.id,
                    &layer_params,
                ));
                let engine = $engine.clone() as Arc<dyn ds_core::map_engine::MapEngine>;
                for api in &wiring.raster_apis {
                    let (engines, collections, api_styles) = match *api {
                        "wms" => (&mut map_engines, &mut map_collections, &mut map_styles),
                        "maps" => (&mut maps_engines, &mut maps_collections, &mut maps_styles),
                        _ => (
                            &mut tiles_engines,
                            &mut tiles_collections,
                            &mut tiles_styles,
                        ),
                    };
                    engines.insert(collection.id.clone(), engine.clone());
                    collections.insert(collection.id.clone(), collection.clone());
                    api_styles.extend(styles.clone());
                }
                info!(
                    "Collection '{}': station symbol layers wired to {:?}",
                    collection.id, wiring.raster_apis
                );
            }
        }};
    }

    // A configured id already registered: a radar site an earlier
    // polar-volume source registered under it. The collection one load
    // registers first keeps the id, as the startup load decides it
    // (`publish_load`, #317); this one fails, naming the site's network.
    macro_rules! id_taken {
        ($id:expr) => {{
            let id: &str = $id;
            [
                &edr_collections,
                &feature_collections,
                &map_collections,
                &maps_collections,
                &tiles_collections,
                &tiles_feature_collections,
                &volume_collections,
            ]
            .iter()
            .any(|registry| registry.contains_key(id))
            .then(|| id_taken_error(id, &pvol_sites))
        }};
    }

    for collection in collections {
        let data_path_display = collection
            .data_path
            .as_deref()
            .map_or("<configured in engine>".into(), ds_core::redact::url);
        info!(
            "Loading collection '{}' ({}) from {}",
            collection.id, collection.engine_type, data_path_display
        );
        if let Some(error) = id_taken!(&collection.id) {
            tracing::error!("Collection '{}': {error}, skipping", collection.id);
            health.push(CollectionHealth {
                id: collection.id.clone(),
                engine_type: collection.engine_type.clone(),
                status: CollectionStatus::Failed,
                error: Some(error),
            });
            continue;
        }

        // Validate engine+API compatibility
        let supported_apis: &[&str] = match collection.engine_type.as_str() {
            "csv" => &["edr", "features", "wms", "maps", "tiles"],
            "geojson" => &["features", "tiles"],
            "geotiff" => &["edr", "wms", "maps", "tiles"],
            "querydata" => &["edr", "wms", "maps", "tiles"],
            "grib" => &["edr", "wms", "maps", "tiles"],
            "zarr" => &["edr", "wms", "maps", "tiles"],
            "satellite" => &["edr", "wms", "maps", "tiles"],
            "netcdf" => &["edr", "wms", "maps", "tiles"],
            "odim" => &["edr", "wms", "maps", "tiles"],
            "odim-volume" => &["edr", "wms", "maps", "tiles", "3dtiles", "features"],
            "cap" => &["features", "wms", "maps", "tiles"],
            "bufr" => &["edr", "features", "wms", "maps", "tiles"],
            "postgis" => &["edr", "features", "tiles", "wms", "maps"],
            "nowcast" => &["wms", "maps", "tiles", "features", "edr"],
            "station-grid" => &["wms", "maps", "tiles", "edr", "features"],
            "period" => &["wms", "maps", "tiles", "edr"],
            _ => &[],
        };
        let unsupported: Vec<&str> = collection
            .apis
            .iter()
            .map(|s| s.as_str())
            .filter(|api| !supported_apis.contains(api))
            .collect();
        if !unsupported.is_empty() {
            tracing::error!(
                "Collection '{}': engine '{}' does not support APIs {:?}, skipping collection",
                collection.id,
                collection.engine_type,
                unsupported
            );
            health.push(CollectionHealth {
                id: collection.id.clone(),
                engine_type: collection.engine_type.clone(),
                status: CollectionStatus::Failed,
                error: Some(format!(
                    "engine '{}' does not support APIs: {:?}",
                    collection.engine_type, unsupported
                )),
            });
            continue;
        }

        match collection.engine_type.as_str() {
            "csv" => {
                let data_path = match collection.data_path.as_deref() {
                    Some(p) => p,
                    None => {
                        tracing::error!(
                            "Collection '{}': csv engine requires data_path, skipping",
                            collection.id
                        );
                        health.push(CollectionHealth {
                            id: collection.id.clone(),
                            engine_type: "csv".into(),
                            status: CollectionStatus::Failed,
                            error: Some("csv engine requires data_path".into()),
                        });
                        continue;
                    }
                };
                let engine = match engine_reuse.take_csv(&collection.id) {
                    Some(engine) => engine,
                    None => {
                        let store = match engine_csv::CsvDataStore::load(data_path) {
                            Ok(s) => s,
                            Err(e) => {
                                tracing::error!(
                                    "Collection '{}': failed to load CSV from {}: {}",
                                    collection.id,
                                    ds_core::redact::url(data_path),
                                    e
                                );
                                health.push(CollectionHealth {
                                    id: collection.id.clone(),
                                    engine_type: "csv".into(),
                                    status: CollectionStatus::Failed,
                                    error: Some(format!("{e}")),
                                });
                                continue;
                            }
                        };

                        info!(
                            "Loaded {} rows, {} locations, {} parameters",
                            store.rows.len(),
                            store.location_index.len(),
                            store.parameter_names.len()
                        );

                        // `[csv.map]` (#1204), already checked by config
                        // validation.
                        let settings = match ds_core::station_map::StationMapSettings::resolve(
                            collection.csv.as_ref().and_then(|c| c.map.as_ref()),
                        ) {
                            Ok(settings) => settings,
                            Err(e) => {
                                tracing::error!(
                                    "Collection '{}': invalid [csv.map] {e}",
                                    collection.id
                                );
                                health.push(CollectionHealth {
                                    id: collection.id.clone(),
                                    engine_type: "csv".into(),
                                    status: CollectionStatus::Failed,
                                    error: Some(format!("invalid [csv.map] {e}")),
                                });
                                continue;
                            }
                        };
                        Arc::new(engine_csv::CsvEngine::new(store).with_station_map(settings))
                    }
                };
                engines_by_id.insert(collection.id.clone(), EngineHandle::Csv(engine.clone()));

                if collection.apis.contains(&"edr".to_string()) {
                    edr_engines.insert(
                        collection.id.clone(),
                        engine.clone() as Arc<dyn ds_core::edr_engine::EdrEngine>,
                    );
                    edr_collections.insert(collection.id.clone(), collection.clone());
                }
                if collection.apis.contains(&"features".to_string()) {
                    feature_engines.insert(
                        collection.id.clone(),
                        engine.clone() as Arc<dyn ds_core::feature_engine::FeatureEngine>,
                    );
                    feature_collections.insert(collection.id.clone(), collection.clone());
                }
                wire_station_layers!(collection, engine);
                health.push(CollectionHealth {
                    id: collection.id.clone(),
                    engine_type: "csv".into(),
                    status: CollectionStatus::Ready,
                    error: None,
                });
            }
            "geojson" => {
                let data_path = match collection.data_path.as_deref() {
                    Some(p) => p,
                    None => {
                        tracing::error!(
                            "Collection '{}': geojson engine requires data_path, skipping",
                            collection.id
                        );
                        health.push(CollectionHealth {
                            id: collection.id.clone(),
                            engine_type: "geojson".into(),
                            status: CollectionStatus::Failed,
                            error: Some("geojson engine requires data_path".into()),
                        });
                        continue;
                    }
                };
                let engine = match engine_reuse.take_geojson(&collection.id) {
                    Some(engine) => engine,
                    None => match engine_geojson::GeoJsonEngine::load(data_path) {
                        Ok(e) => Arc::new(e),
                        Err(e) => {
                            tracing::error!(
                                "Collection '{}': failed to load GeoJSON from {}: {}",
                                collection.id,
                                ds_core::redact::url(data_path),
                                e
                            );
                            health.push(CollectionHealth {
                                id: collection.id.clone(),
                                engine_type: "geojson".into(),
                                status: CollectionStatus::Failed,
                                error: Some(format!("{e}")),
                            });
                            continue;
                        }
                    },
                };
                engines_by_id.insert(collection.id.clone(), EngineHandle::Geojson(engine.clone()));

                info!(
                    "Loaded {} features, extent: {:?}",
                    engine.feature_count(),
                    engine.spatial_extent()
                );

                if collection.apis.contains(&"features".to_string()) {
                    feature_engines.insert(
                        collection.id.clone(),
                        engine.clone() as Arc<dyn ds_core::feature_engine::FeatureEngine>,
                    );
                    feature_collections.insert(collection.id.clone(), collection.clone());
                }
                if collection.apis.contains(&"tiles".to_string()) {
                    tiles_feature_engines.insert(
                        collection.id.clone(),
                        engine.clone() as Arc<dyn ds_core::feature_engine::FeatureEngine>,
                    );
                    tiles_feature_collections.insert(collection.id.clone(), collection.clone());
                }
                health.push(CollectionHealth {
                    id: collection.id.clone(),
                    engine_type: "geojson".into(),
                    status: CollectionStatus::Ready,
                    error: None,
                });
            }
            "geotiff" => {
                let geotiff_config = match collection.geotiff.as_ref() {
                    Some(c) => c,
                    None => {
                        tracing::error!(
                            "Collection '{}': engine_type 'geotiff' but missing [collections.geotiff] config, skipping",
                            collection.id
                        );
                        health.push(CollectionHealth {
                            id: collection.id.clone(),
                            engine_type: "geotiff".into(),
                            status: CollectionStatus::Failed,
                            error: Some("missing [collections.geotiff] config".into()),
                        });
                        continue;
                    }
                };

                let mut reused_engine = false;
                let engine = match engine_reuse.take_geotiff(&collection.id) {
                    Some(e) => {
                        reused_engine = true;
                        info!(
                            "Collection '{}': config unchanged — reusing live engine",
                            collection.id
                        );
                        let (engine, config) = (e.clone(), collection.clone());
                        cache_resizes.push(Box::new(move || {
                            let sizes = if plan_sized {
                                crate::cache_plan::plan_kept_geotiff(&config, &engine)
                            } else {
                                config.geotiff.clone()
                            };
                            if let Some(geotiff) = &sizes {
                                engine.apply_cache_sizes(geotiff);
                            }
                            crate::cache_plan::register_geotiff(&config, &engine);
                        }));
                        e
                    }
                    None => match engine_geotiff::GeoTiffEngine::new(
                        &collection.id,
                        collection.data_path.as_deref(),
                        geotiff_config,
                    ) {
                        Ok(e) => Arc::new(e),
                        Err(e) => {
                            tracing::error!(
                                "Collection '{}': failed to initialize GeoTIFF engine: {}",
                                collection.id,
                                e
                            );
                            health.push(CollectionHealth {
                                id: collection.id.clone(),
                                engine_type: "geotiff".into(),
                                status: CollectionStatus::Failed,
                                error: Some(format!("{e}")),
                            });
                            continue;
                        }
                    },
                };
                engines_by_id.insert(collection.id.clone(), EngineHandle::Geotiff(engine.clone()));

                if let Some((start, end)) =
                    ds_core::edr_engine::EdrEngine::get_temporal_extent(engine.as_ref())
                {
                    info!(
                        "Collection '{}': temporal extent {} to {}",
                        collection.id, start, end
                    );
                }

                geotiff_engines.push(engine.clone());
                // A reused engine's entry, whose size source may be new, is
                // staged with its resize: a rejected reload leaves the plan
                // as it was (#1311).
                if !reused_engine {
                    crate::cache_plan::register_geotiff(collection, &engine);
                }

                if collection.apis.contains(&"edr".to_string()) {
                    edr_engines.insert(
                        collection.id.clone(),
                        engine.clone() as Arc<dyn ds_core::edr_engine::EdrEngine>,
                    );
                    edr_collections.insert(collection.id.clone(), collection.clone());
                    edr_styles.extend(collection_layer_styles(
                        style_ctx,
                        &mut styles_cache,
                        collection,
                        engine.as_ref(),
                        &[],
                        &bundle_index,
                    ));
                }
                if collection.apis.contains(&"wms".to_string()) {
                    map_engines.insert(
                        collection.id.clone(),
                        engine.clone() as Arc<dyn ds_core::map_engine::MapEngine>,
                    );
                    register_point_engine(
                        &mut wms_point_engines,
                        &collection.id,
                        engine.clone() as Arc<dyn ds_core::edr_engine::EdrEngine>,
                    );
                    map_collections.insert(collection.id.clone(), collection.clone());

                    map_styles.extend(collection_layer_styles(
                        style_ctx,
                        &mut styles_cache,
                        collection,
                        engine.as_ref(),
                        &[],
                        &bundle_index,
                    ));

                    info!("Collection '{}': wired to WMS API", collection.id);
                }
                if collection.apis.contains(&"maps".to_string()) {
                    maps_engines.insert(
                        collection.id.clone(),
                        engine.clone() as Arc<dyn ds_core::map_engine::MapEngine>,
                    );
                    maps_collections.insert(collection.id.clone(), collection.clone());

                    maps_styles.extend(collection_layer_styles(
                        style_ctx,
                        &mut styles_cache,
                        collection,
                        engine.as_ref(),
                        &[],
                        &bundle_index,
                    ));

                    info!("Collection '{}': wired to Maps API", collection.id);
                }
                if collection.apis.contains(&"tiles".to_string()) {
                    tiles_engines.insert(
                        collection.id.clone(),
                        engine.clone() as Arc<dyn ds_core::map_engine::MapEngine>,
                    );
                    tiles_collections.insert(collection.id.clone(), collection.clone());

                    tiles_styles.extend(collection_layer_styles(
                        style_ctx,
                        &mut styles_cache,
                        collection,
                        engine.as_ref(),
                        &[],
                        &bundle_index,
                    ));

                    info!("Collection '{}': wired to Tiles API", collection.id);
                }

                // GeoTIFF starts degraded (no data yet until first poll), unless
                // the initial scan already found files.
                let has_data =
                    ds_core::edr_engine::EdrEngine::get_temporal_extent(engine.as_ref()).is_some();
                health.push(CollectionHealth {
                    id: collection.id.clone(),
                    engine_type: "geotiff".into(),
                    status: if has_data {
                        CollectionStatus::Ready
                    } else {
                        CollectionStatus::Degraded
                    },
                    error: if has_data {
                        None
                    } else {
                        Some("no data files found yet (waiting for poll)".into())
                    },
                });
            }
            "querydata" => {
                let data_path = match collection.data_path.as_deref() {
                    Some(p) => p,
                    None => {
                        tracing::error!(
                            "Collection '{}': engine_type 'querydata' requires data_path, skipping",
                            collection.id
                        );
                        health.push(CollectionHealth {
                            id: collection.id.clone(),
                            engine_type: "querydata".into(),
                            status: CollectionStatus::Failed,
                            error: Some("missing data_path".into()),
                        });
                        continue;
                    }
                };

                let qd_config = collection.querydata.as_ref();
                let wms_param = qd_config.and_then(|c| c.wms_parameter.as_deref());
                let poll_secs = qd_config.map_or(30, |c| c.poll_interval_secs);
                let max_runs = qd_config.map_or(4, |c| c.max_runs);

                let mut reused_engine = false;
                let engine = match engine_reuse.take_querydata(&collection.id) {
                    Some(e) => {
                        reused_engine = true;
                        info!(
                            "Collection '{}': config unchanged — reusing live engine",
                            collection.id
                        );
                        e
                    }
                    None => match engine_querydata::QueryDataEngine::with_level(
                        std::path::Path::new(data_path),
                        &collection.id,
                        wms_param,
                        poll_secs,
                        max_runs,
                        qd_config.and_then(|c| c.level),
                    ) {
                        Ok(e) => Arc::new(e),
                        Err(e) => {
                            tracing::error!(
                                "Collection '{}': failed to initialize QueryData engine: {}",
                                collection.id,
                                e
                            );
                            health.push(CollectionHealth {
                                id: collection.id.clone(),
                                engine_type: "querydata".into(),
                                status: CollectionStatus::Failed,
                                error: Some(format!("{e}")),
                            });
                            continue;
                        }
                    },
                };
                engines_by_id.insert(
                    collection.id.clone(),
                    EngineHandle::QueryData(engine.clone()),
                );

                querydata_engines.push(engine.clone());

                let (map_engine, edr_engine) = derived_wrapped(
                    &collection.id,
                    collection,
                    &engine,
                    reused_engine,
                    &mut engine_reuse,
                    &mut wind_by_id,
                );

                // Get parameter list for per-parameter-layer styles
                let raster_info = map_engine.raster_info();
                let raster_params = raster_info.parameters;

                if collection.apis.contains(&"edr".to_string()) {
                    edr_engines.insert(collection.id.clone(), edr_engine.clone());
                    edr_collections.insert(collection.id.clone(), collection.clone());
                    edr_styles.extend(collection_layer_styles(
                        style_ctx,
                        &mut styles_cache,
                        collection,
                        map_engine.as_ref(),
                        &raster_params,
                        &bundle_index,
                    ));
                }

                if collection.apis.contains(&"wms".to_string()) {
                    map_engines.insert(collection.id.clone(), map_engine.clone());
                    register_point_engine(
                        &mut wms_point_engines,
                        &collection.id,
                        edr_engine.clone(),
                    );
                    map_collections.insert(collection.id.clone(), collection.clone());
                    map_styles.extend(collection_layer_styles(
                        style_ctx,
                        &mut styles_cache,
                        collection,
                        map_engine.as_ref(),
                        &raster_params,
                        &bundle_index,
                    ));
                    info!("Collection '{}': wired to WMS API", collection.id);
                }
                if collection.apis.contains(&"maps".to_string()) {
                    maps_engines.insert(collection.id.clone(), map_engine.clone());
                    maps_collections.insert(collection.id.clone(), collection.clone());
                    maps_styles.extend(collection_layer_styles(
                        style_ctx,
                        &mut styles_cache,
                        collection,
                        map_engine.as_ref(),
                        &raster_params,
                        &bundle_index,
                    ));
                    info!("Collection '{}': wired to Maps API", collection.id);
                }
                if collection.apis.contains(&"tiles".to_string()) {
                    tiles_engines.insert(collection.id.clone(), map_engine.clone());
                    tiles_collections.insert(collection.id.clone(), collection.clone());
                    tiles_styles.extend(collection_layer_styles(
                        style_ctx,
                        &mut styles_cache,
                        collection,
                        map_engine.as_ref(),
                        &raster_params,
                        &bundle_index,
                    ));
                    info!("Collection '{}': wired to Tiles API", collection.id);
                }

                let has_data = engine.has_data();
                health.push(CollectionHealth {
                    id: collection.id.clone(),
                    engine_type: "querydata".into(),
                    status: if has_data {
                        CollectionStatus::Ready
                    } else {
                        CollectionStatus::Degraded
                    },
                    error: if has_data {
                        None
                    } else {
                        Some("no .sqd files found yet (waiting for poll)".into())
                    },
                });
            }
            "grib" => {
                let grib_config = match collection.grib.as_ref() {
                    Some(c) => c,
                    None => {
                        tracing::error!(
                            "Collection '{}': engine_type 'grib' but missing [collections.grib] config, skipping",
                            collection.id
                        );
                        health.push(CollectionHealth {
                            id: collection.id.clone(),
                            engine_type: "grib".into(),
                            status: CollectionStatus::Failed,
                            error: Some("missing [collections.grib] config".into()),
                        });
                        continue;
                    }
                };

                let mut reused_engine = false;
                let engine = match engine_reuse.take_grib(&collection.id) {
                    Some(e) => {
                        reused_engine = true;
                        info!(
                            "Collection '{}': config unchanged — reusing live engine",
                            collection.id
                        );
                        let (engine, config) = (e.clone(), collection.clone());
                        cache_resizes.push(Box::new(move || {
                            if let Some(grib) = &config.grib {
                                if plan_sized {
                                    let kept = crate::cache_plan::plan_kept_grib(grib, &engine);
                                    engine.apply_cache_sizes(&kept);
                                } else {
                                    engine.apply_cache_sizes(grib);
                                }
                            }
                            crate::cache_plan::register_grib(&config, &engine);
                        }));
                        e
                    }
                    None => match engine_grib::GribEngine::new_with_state(
                        &collection.id,
                        grib_config,
                        state_store(),
                    ) {
                        Ok(e) => Arc::new(e),
                        Err(e) => {
                            tracing::error!(
                                "Collection '{}': failed to initialize GRIB engine: {}",
                                collection.id,
                                e
                            );
                            health.push(CollectionHealth {
                                id: collection.id.clone(),
                                engine_type: "grib".into(),
                                status: CollectionStatus::Failed,
                                error: Some(format!("{e}")),
                            });
                            continue;
                        }
                    },
                };
                engine.learn_records_into(discovery.learned().clone());
                engines_by_id.insert(collection.id.clone(), EngineHandle::Grib(engine.clone()));

                if let Some((start, end)) =
                    ds_core::edr_engine::EdrEngine::get_temporal_extent(engine.as_ref())
                {
                    info!(
                        "Collection '{}': temporal extent {} to {}",
                        collection.id, start, end
                    );
                }

                grib_engines.push(engine.clone());
                // Staged for a reused engine, as for GeoTIFF above.
                if !reused_engine {
                    crate::cache_plan::register_grib(collection, &engine);
                }

                let views: Vec<_> = if grib_config.level_types.is_some() {
                    engine
                        .level_collections()
                        .into_iter()
                        .map(Arc::new)
                        .collect()
                } else {
                    vec![engine.clone()]
                };
                if views.is_empty() {
                    health.push(CollectionHealth {
                        id: collection.id.clone(),
                        engine_type: "grib".into(),
                        status: CollectionStatus::Degraded,
                        error: Some(
                            "no enabled GRIB level families found yet (waiting for poll)".into(),
                        ),
                    });
                }
                let source_id = collection.id.clone();
                for engine in views {
                    let mut view_config = collection.clone();
                    if let Some(family) = engine.level_type() {
                        view_config.id = engine.collection_id().to_owned();
                        view_config.title = format!("{} — {}", collection.title, family.label());
                        view_config.description =
                            format!("{} ({})", collection.description, family.label());
                    }
                    let collection = &view_config;
                    let (map_engine, edr_engine) = derived_wrapped(
                        &source_id,
                        collection,
                        &engine,
                        reused_engine,
                        &mut engine_reuse,
                        &mut wind_by_id,
                    );
                    // Get parameter list for per-parameter-layer styles
                    let raster_info = map_engine.raster_info();
                    let raster_params = raster_info.parameters;

                    if collection.apis.contains(&"edr".to_string()) {
                        edr_engines.insert(collection.id.clone(), edr_engine.clone());
                        edr_collections.insert(collection.id.clone(), collection.clone());
                        edr_styles.extend(collection_layer_styles(
                            style_ctx,
                            &mut styles_cache,
                            collection,
                            map_engine.as_ref(),
                            &raster_params,
                            &bundle_index,
                        ));
                    }

                    if collection.apis.contains(&"wms".to_string()) {
                        map_engines.insert(collection.id.clone(), map_engine.clone());
                        register_point_engine(
                            &mut wms_point_engines,
                            &collection.id,
                            edr_engine.clone(),
                        );
                        map_collections.insert(collection.id.clone(), collection.clone());
                        map_styles.extend(collection_layer_styles(
                            style_ctx,
                            &mut styles_cache,
                            collection,
                            map_engine.as_ref(),
                            &raster_params,
                            &bundle_index,
                        ));
                        info!("Collection '{}': wired to WMS API", collection.id);
                    }
                    if collection.apis.contains(&"maps".to_string()) {
                        maps_engines.insert(collection.id.clone(), map_engine.clone());
                        maps_collections.insert(collection.id.clone(), collection.clone());
                        maps_styles.extend(collection_layer_styles(
                            style_ctx,
                            &mut styles_cache,
                            collection,
                            map_engine.as_ref(),
                            &raster_params,
                            &bundle_index,
                        ));
                        info!("Collection '{}': wired to Maps API", collection.id);
                    }
                    if collection.apis.contains(&"tiles".to_string()) {
                        tiles_engines.insert(collection.id.clone(), map_engine.clone());
                        tiles_collections.insert(collection.id.clone(), collection.clone());
                        tiles_styles.extend(collection_layer_styles(
                            style_ctx,
                            &mut styles_cache,
                            collection,
                            map_engine.as_ref(),
                            &raster_params,
                            &bundle_index,
                        ));
                        info!("Collection '{}': wired to Tiles API", collection.id);
                    }

                    let has_data =
                        ds_core::edr_engine::EdrEngine::get_temporal_extent(engine.as_ref())
                            .is_some();
                    health.push(CollectionHealth {
                        id: collection.id.clone(),
                        engine_type: "grib".into(),
                        status: if has_data {
                            CollectionStatus::Ready
                        } else {
                            CollectionStatus::Degraded
                        },
                        error: if has_data {
                            None
                        } else {
                            Some("no forecast data found yet (waiting for poll)".into())
                        },
                    });
                }
            }
            "zarr" => {
                let zarr_config = match collection.zarr.as_ref() {
                    Some(c) => c,
                    None => {
                        tracing::error!(
                            "Collection '{}': engine_type 'zarr' but missing [collections.zarr] config, skipping",
                            collection.id
                        );
                        health.push(CollectionHealth {
                            id: collection.id.clone(),
                            engine_type: "zarr".into(),
                            status: CollectionStatus::Failed,
                            error: Some("missing [collections.zarr] config".into()),
                        });
                        continue;
                    }
                };

                let mut reused_engine = false;
                let engine = match engine_reuse.take_zarr(&collection.id) {
                    Some(e) => {
                        reused_engine = true;
                        info!(
                            "Collection '{}': config unchanged — reusing live engine",
                            collection.id
                        );
                        e
                    }
                    None => match engine_zarr::ZarrEngine::new(&collection.id, zarr_config) {
                        Ok(e) => Arc::new(e),
                        Err(e) => {
                            tracing::error!(
                                "Collection '{}': failed to initialize Zarr engine: {}",
                                collection.id,
                                e
                            );
                            health.push(CollectionHealth {
                                id: collection.id.clone(),
                                engine_type: "zarr".into(),
                                status: CollectionStatus::Failed,
                                error: Some(format!("{e}")),
                            });
                            continue;
                        }
                    },
                };
                engines_by_id.insert(collection.id.clone(), EngineHandle::Zarr(engine.clone()));

                let temporal_extent =
                    ds_core::edr_engine::EdrEngine::get_temporal_extent(engine.as_ref());
                if let Some((start, end)) = temporal_extent {
                    info!(
                        "Collection '{}': temporal extent {} to {}",
                        collection.id, start, end
                    );
                }

                zarr_engines.push(engine.clone());
                crate::cache_plan::register_zarr(collection, &engine);

                let (map_engine, edr_engine) = derived_wrapped(
                    &collection.id,
                    collection,
                    &engine,
                    reused_engine,
                    &mut engine_reuse,
                    &mut wind_by_id,
                );

                // Per-parameter-layer styles (one WMS/Maps/Tiles layer per Zarr
                // variable, and per derived wind speed or geopotential height).
                let raster_info = map_engine.raster_info();
                let raster_params = raster_info.parameters;

                if collection.apis.contains(&"edr".to_string()) {
                    edr_engines.insert(collection.id.clone(), edr_engine.clone());
                    edr_collections.insert(collection.id.clone(), collection.clone());
                    edr_styles.extend(collection_layer_styles(
                        style_ctx,
                        &mut styles_cache,
                        collection,
                        map_engine.as_ref(),
                        &raster_params,
                        &bundle_index,
                    ));
                    info!("Collection '{}': wired to EDR API", collection.id);
                }

                if collection.apis.contains(&"wms".to_string()) {
                    map_engines.insert(collection.id.clone(), map_engine.clone());
                    register_point_engine(
                        &mut wms_point_engines,
                        &collection.id,
                        edr_engine.clone(),
                    );
                    map_collections.insert(collection.id.clone(), collection.clone());
                    map_styles.extend(collection_layer_styles(
                        style_ctx,
                        &mut styles_cache,
                        collection,
                        map_engine.as_ref(),
                        &raster_params,
                        &bundle_index,
                    ));
                    info!("Collection '{}': wired to WMS API", collection.id);
                }
                if collection.apis.contains(&"maps".to_string()) {
                    maps_engines.insert(collection.id.clone(), map_engine.clone());
                    maps_collections.insert(collection.id.clone(), collection.clone());
                    maps_styles.extend(collection_layer_styles(
                        style_ctx,
                        &mut styles_cache,
                        collection,
                        map_engine.as_ref(),
                        &raster_params,
                        &bundle_index,
                    ));
                    info!("Collection '{}': wired to Maps API", collection.id);
                }
                if collection.apis.contains(&"tiles".to_string()) {
                    tiles_engines.insert(collection.id.clone(), map_engine.clone());
                    tiles_collections.insert(collection.id.clone(), collection.clone());
                    tiles_styles.extend(collection_layer_styles(
                        style_ctx,
                        &mut styles_cache,
                        collection,
                        map_engine.as_ref(),
                        &raster_params,
                        &bundle_index,
                    ));
                    info!("Collection '{}': wired to Tiles API", collection.id);
                }

                let has_data = temporal_extent.is_some();
                health.push(CollectionHealth {
                    id: collection.id.clone(),
                    engine_type: "zarr".into(),
                    status: if has_data {
                        CollectionStatus::Ready
                    } else {
                        CollectionStatus::Degraded
                    },
                    error: if has_data {
                        None
                    } else {
                        Some("no Zarr data found yet (waiting for poll)".into())
                    },
                });
            }
            "satellite" => {
                let satellite_config = match collection.satellite.as_ref() {
                    Some(c) => c,
                    None => {
                        tracing::error!(
                            "Collection '{}': engine_type 'satellite' but missing [collections.satellite] config, skipping",
                            collection.id
                        );
                        health.push(CollectionHealth {
                            id: collection.id.clone(),
                            engine_type: "satellite".into(),
                            status: CollectionStatus::Failed,
                            error: Some("missing [collections.satellite] config".into()),
                        });
                        continue;
                    }
                };

                let engine = match engine_reuse.take_satellite(&collection.id) {
                    Some(e) => {
                        info!(
                            "Collection '{}': config unchanged — reusing live engine",
                            collection.id
                        );
                        e
                    }
                    None => match engine_satellite::SatelliteEngine::new(
                        &collection.id,
                        satellite_config,
                    ) {
                        Ok(e) => Arc::new(e),
                        Err(e) => {
                            tracing::error!(
                                "Collection '{}': failed to initialize satellite engine: {}",
                                collection.id,
                                e
                            );
                            health.push(CollectionHealth {
                                id: collection.id.clone(),
                                engine_type: "satellite".into(),
                                status: CollectionStatus::Failed,
                                error: Some(format!("{e}")),
                            });
                            continue;
                        }
                    },
                };
                engines_by_id.insert(
                    collection.id.clone(),
                    EngineHandle::Satellite(engine.clone()),
                );
                satellite_engines.push(engine.clone());

                // One WMS/Maps/Tiles layer per product. The parameters come
                // from config, so styles resolve before the first scan lands.
                let raster_info = ds_core::map_engine::MapEngine::raster_info(engine.as_ref());
                let raster_params = raster_info.parameters;
                if collection.apis.contains(&"edr".to_string()) {
                    edr_engines.insert(
                        collection.id.clone(),
                        engine.clone() as Arc<dyn ds_core::edr_engine::EdrEngine>,
                    );
                    edr_collections.insert(collection.id.clone(), collection.clone());
                    edr_styles.extend(collection_layer_styles(
                        style_ctx,
                        &mut styles_cache,
                        collection,
                        engine.as_ref(),
                        &raster_params,
                        &bundle_index,
                    ));
                    info!("Collection '{}': wired to EDR API", collection.id);
                }
                if collection.apis.contains(&"wms".to_string()) {
                    map_engines.insert(
                        collection.id.clone(),
                        engine.clone() as Arc<dyn ds_core::map_engine::MapEngine>,
                    );
                    register_point_engine(
                        &mut wms_point_engines,
                        &collection.id,
                        engine.clone() as Arc<dyn ds_core::edr_engine::EdrEngine>,
                    );
                    map_collections.insert(collection.id.clone(), collection.clone());
                    map_styles.extend(collection_layer_styles(
                        style_ctx,
                        &mut styles_cache,
                        collection,
                        engine.as_ref(),
                        &raster_params,
                        &bundle_index,
                    ));
                    info!("Collection '{}': wired to WMS API", collection.id);
                }
                if collection.apis.contains(&"maps".to_string()) {
                    maps_engines.insert(
                        collection.id.clone(),
                        engine.clone() as Arc<dyn ds_core::map_engine::MapEngine>,
                    );
                    maps_collections.insert(collection.id.clone(), collection.clone());
                    maps_styles.extend(collection_layer_styles(
                        style_ctx,
                        &mut styles_cache,
                        collection,
                        engine.as_ref(),
                        &raster_params,
                        &bundle_index,
                    ));
                    info!("Collection '{}': wired to Maps API", collection.id);
                }
                if collection.apis.contains(&"tiles".to_string()) {
                    tiles_engines.insert(
                        collection.id.clone(),
                        engine.clone() as Arc<dyn ds_core::map_engine::MapEngine>,
                    );
                    tiles_collections.insert(collection.id.clone(), collection.clone());
                    tiles_styles.extend(collection_layer_styles(
                        style_ctx,
                        &mut styles_cache,
                        collection,
                        engine.as_ref(),
                        &raster_params,
                        &bundle_index,
                    ));
                    info!("Collection '{}': wired to Tiles API", collection.id);
                }

                // Live status comes from `/health` (`live_health`); at load the
                // first poll has not run yet.
                let (status, error) = match engine.live_health() {
                    Some(ds_core::health::LiveStatus::Ready) => (CollectionStatus::Ready, None),
                    Some(live) => (CollectionStatus::Degraded, live.degraded_reason()),
                    None => (CollectionStatus::Degraded, None),
                };
                health.push(CollectionHealth {
                    id: collection.id.clone(),
                    engine_type: "satellite".into(),
                    status,
                    error,
                });
            }
            "netcdf" => {
                let netcdf_config = match collection.netcdf.as_ref() {
                    Some(c) => c,
                    None => {
                        tracing::error!(
                            "Collection '{}': engine_type 'netcdf' but missing [collections.netcdf] config, skipping",
                            collection.id
                        );
                        health.push(CollectionHealth {
                            id: collection.id.clone(),
                            engine_type: "netcdf".into(),
                            status: CollectionStatus::Failed,
                            error: Some("missing [collections.netcdf] config".into()),
                        });
                        continue;
                    }
                };

                let mut reused_engine = false;
                let engine = match engine_reuse.take_netcdf(&collection.id) {
                    Some(e) => {
                        reused_engine = true;
                        info!(
                            "Collection '{}': config unchanged — reusing live engine",
                            collection.id
                        );
                        e
                    }
                    None => match engine_netcdf::NetcdfEngine::new_with_state(
                        &collection.id,
                        netcdf_config,
                        state_store(),
                    ) {
                        Ok(e) => Arc::new(e),
                        Err(e) => {
                            tracing::error!(
                                "Collection '{}': failed to initialize NetCDF engine: {}",
                                collection.id,
                                e
                            );
                            health.push(CollectionHealth {
                                id: collection.id.clone(),
                                engine_type: "netcdf".into(),
                                status: CollectionStatus::Failed,
                                error: Some(format!("{e}")),
                            });
                            continue;
                        }
                    },
                };
                engines_by_id.insert(collection.id.clone(), EngineHandle::Netcdf(engine.clone()));
                netcdf_engines.push(engine.clone());

                // One WMS/Maps/Tiles layer per variable, and the wind speed
                // derived from u/v components (#897) and the geopotential
                // height derived from geopotential (#948). The layers come from
                // the files, so a fresh engine has none until the immediate
                // first tick of its poll loop; the recovery loop then
                // registers the collection again with their styles. It
                // compares the engine's own variables, so those are kept.
                let (map_engine, edr_engine) = derived_wrapped(
                    &collection.id,
                    collection,
                    &engine,
                    reused_engine,
                    &mut engine_reuse,
                    &mut wind_by_id,
                );
                netcdf_parameters.insert(
                    collection.id.clone(),
                    ds_core::map_engine::MapEngine::raster_info(engine.as_ref()).parameters,
                );
                let raster_params = map_engine.raster_info().parameters;
                if collection.apis.contains(&"edr".to_string()) {
                    edr_engines.insert(collection.id.clone(), edr_engine.clone());
                    edr_collections.insert(collection.id.clone(), collection.clone());
                    edr_styles.extend(collection_layer_styles(
                        style_ctx,
                        &mut styles_cache,
                        collection,
                        engine.as_ref(),
                        &raster_params,
                        &bundle_index,
                    ));
                    info!("Collection '{}': wired to EDR API", collection.id);
                }
                if collection.apis.contains(&"wms".to_string()) {
                    map_engines.insert(collection.id.clone(), map_engine.clone());
                    register_point_engine(
                        &mut wms_point_engines,
                        &collection.id,
                        edr_engine.clone(),
                    );
                    map_collections.insert(collection.id.clone(), collection.clone());
                    map_styles.extend(collection_layer_styles(
                        style_ctx,
                        &mut styles_cache,
                        collection,
                        map_engine.as_ref(),
                        &raster_params,
                        &bundle_index,
                    ));
                    info!("Collection '{}': wired to WMS API", collection.id);
                }
                if collection.apis.contains(&"maps".to_string()) {
                    maps_engines.insert(collection.id.clone(), map_engine.clone());
                    maps_collections.insert(collection.id.clone(), collection.clone());
                    maps_styles.extend(collection_layer_styles(
                        style_ctx,
                        &mut styles_cache,
                        collection,
                        map_engine.as_ref(),
                        &raster_params,
                        &bundle_index,
                    ));
                    info!("Collection '{}': wired to Maps API", collection.id);
                }
                if collection.apis.contains(&"tiles".to_string()) {
                    tiles_engines.insert(collection.id.clone(), map_engine.clone());
                    tiles_collections.insert(collection.id.clone(), collection.clone());
                    tiles_styles.extend(collection_layer_styles(
                        style_ctx,
                        &mut styles_cache,
                        collection,
                        map_engine.as_ref(),
                        &raster_params,
                        &bundle_index,
                    ));
                    info!("Collection '{}': wired to Tiles API", collection.id);
                }

                // Live status comes from `/health` (`live_health`).
                let (status, error) = match engine.live_health() {
                    Some(ds_core::health::LiveStatus::Ready) => (CollectionStatus::Ready, None),
                    Some(live) => (CollectionStatus::Degraded, live.degraded_reason()),
                    None => (CollectionStatus::Degraded, None),
                };
                health.push(CollectionHealth {
                    id: collection.id.clone(),
                    engine_type: "netcdf".into(),
                    status,
                    error,
                });
            }
            "odim" => {
                let odim_cfg = match collection.odim.as_ref() {
                    Some(c) => c,
                    None => {
                        tracing::error!(
                            "Collection '{}': engine_type 'odim' but missing [collections.odim] config, skipping",
                            collection.id
                        );
                        health.push(CollectionHealth {
                            id: collection.id.clone(),
                            engine_type: "odim".into(),
                            status: CollectionStatus::Failed,
                            error: Some("missing [collections.odim] config".into()),
                        });
                        continue;
                    }
                };
                let engine = match engine_reuse.take_odim(&collection.id) {
                    Some(e) => {
                        info!(
                            "Collection '{}': config unchanged — reusing live engine",
                            collection.id
                        );
                        e
                    }
                    None => match engine_odim::OdimEngine::new(
                        &collection.id,
                        collection.data_path.as_deref(),
                        odim_cfg,
                    ) {
                        Ok(e) => Arc::new(e),
                        Err(e) => {
                            tracing::error!(
                                "Collection '{}': failed to initialize ODIM engine: {}",
                                collection.id,
                                e
                            );
                            health.push(CollectionHealth {
                                id: collection.id.clone(),
                                engine_type: "odim".into(),
                                status: CollectionStatus::Failed,
                                error: Some(format!("{e}")),
                            });
                            continue;
                        }
                    },
                };
                engines_by_id.insert(collection.id.clone(), EngineHandle::Odim(engine.clone()));

                odim_engines.push(engine.clone());

                let raster_info = ds_core::map_engine::MapEngine::raster_info(engine.as_ref());
                let raster_params = raster_info.parameters;

                if collection.apis.contains(&"edr".to_string()) {
                    edr_engines.insert(
                        collection.id.clone(),
                        engine.clone() as Arc<dyn ds_core::edr_engine::EdrEngine>,
                    );
                    edr_collections.insert(collection.id.clone(), collection.clone());
                    edr_styles.extend(collection_layer_styles(
                        style_ctx,
                        &mut styles_cache,
                        collection,
                        engine.as_ref(),
                        &raster_params,
                        &bundle_index,
                    ));
                    info!("Collection '{}': wired to EDR API", collection.id);
                }

                if collection.apis.contains(&"wms".to_string()) {
                    map_engines.insert(
                        collection.id.clone(),
                        engine.clone() as Arc<dyn ds_core::map_engine::MapEngine>,
                    );
                    register_point_engine(
                        &mut wms_point_engines,
                        &collection.id,
                        engine.clone() as Arc<dyn ds_core::edr_engine::EdrEngine>,
                    );
                    map_collections.insert(collection.id.clone(), collection.clone());
                    map_styles.extend(collection_layer_styles(
                        style_ctx,
                        &mut styles_cache,
                        collection,
                        engine.as_ref(),
                        &raster_params,
                        &bundle_index,
                    ));
                    info!("Collection '{}': wired to WMS API", collection.id);
                }
                if collection.apis.contains(&"maps".to_string()) {
                    maps_engines.insert(
                        collection.id.clone(),
                        engine.clone() as Arc<dyn ds_core::map_engine::MapEngine>,
                    );
                    maps_collections.insert(collection.id.clone(), collection.clone());
                    maps_styles.extend(collection_layer_styles(
                        style_ctx,
                        &mut styles_cache,
                        collection,
                        engine.as_ref(),
                        &raster_params,
                        &bundle_index,
                    ));
                    info!("Collection '{}': wired to Maps API", collection.id);
                }
                if collection.apis.contains(&"tiles".to_string()) {
                    tiles_engines.insert(
                        collection.id.clone(),
                        engine.clone() as Arc<dyn ds_core::map_engine::MapEngine>,
                    );
                    tiles_collections.insert(collection.id.clone(), collection.clone());
                    tiles_styles.extend(collection_layer_styles(
                        style_ctx,
                        &mut styles_cache,
                        collection,
                        engine.as_ref(),
                        &raster_params,
                        &bundle_index,
                    ));
                    info!("Collection '{}': wired to Tiles API", collection.id);
                }

                health.push(CollectionHealth {
                    id: collection.id.clone(),
                    engine_type: "odim".into(),
                    status: CollectionStatus::Ready,
                    error: None,
                });
            }
            "odim-volume" => {
                let odim_cfg = match collection.odim.as_ref() {
                    Some(c) => c,
                    None => {
                        tracing::error!(
                            "Collection '{}': engine_type 'odim-volume' but missing [collections.odim] config, skipping",
                            collection.id
                        );
                        health.push(CollectionHealth {
                            id: collection.id.clone(),
                            engine_type: "odim-volume".into(),
                            status: CollectionStatus::Failed,
                            error: Some("missing [collections.odim] config".into()),
                        });
                        continue;
                    }
                };
                // Reuse skips the expensive synchronous bootstrap scan (a full
                // re-parse of every retained volume); the per-site expansion
                // below still re-runs against the live catalog, so radar sites
                // that appeared since the last load surface on this reload.
                // A recovery pass also hands over the sites the live registry
                // holds, to register again (#1462).
                let mut kept = std::collections::BTreeMap::new();
                let engine = match engine_reuse.take_odim_volume(&collection.id) {
                    Some(e) => {
                        info!(
                            "Collection '{}': config unchanged — reusing live engine",
                            collection.id
                        );
                        kept = engine_reuse
                            .pvol_sites
                            .remove(&collection.id)
                            .unwrap_or_default();
                        e
                    }
                    None => match engine_odim::PolarVolumeEngine::new(
                        &collection.id,
                        collection.data_path.as_deref(),
                        odim_cfg,
                    ) {
                        Ok(e) => Arc::new(e),
                        Err(e) => {
                            tracing::error!(
                                "Collection '{}': failed to initialize ODIM polar-volume engine: {}",
                                collection.id,
                                e
                            );
                            health.push(CollectionHealth {
                                id: collection.id.clone(),
                                engine_type: "odim-volume".into(),
                                status: CollectionStatus::Failed,
                                error: Some(format!("{e}")),
                            });
                            continue;
                        }
                    },
                };
                engines_by_id.insert(
                    collection.id.clone(),
                    EngineHandle::OdimVolume(engine.clone()),
                );

                odim_volume_engines.push(engine.clone());

                // One PVOL source expands into N per-site OGC
                // collections — one per radar `nod`, parameter = bare
                // quantity. The owning engine keeps the single scan, parse
                // cache, and poll loop; each site gets a cheap
                // `PolarVolumeSiteView` over the shared catalog. The site
                // set is the catalog snapshot this load reads; a site a
                // later poll finds is registered by the recovery loop
                // (`pvol_registration_changed`, #1462), which re-runs this
                // expansion with the engine reused.
                // `(nod, label)` from one snapshot — enumerates only sites
                // with usable metadata, so no empty/broken collection is
                // registered, and the id+title stay consistent if a poll
                // swaps the catalog mid-registration. The third member is
                // `None` for a site of the catalog, whose quantities its
                // view reports, and a kept site's registered quantities.
                let mut sites: Vec<(
                    String,
                    String,
                    Option<Vec<ds_core::map_engine::ParameterInfo>>,
                )> = engine
                    .sites()
                    .into_iter()
                    .map(|(nod, label)| (nod, label, None))
                    .collect();
                // A recovery pass drops no site for an outage (#1462): one
                // the live registry holds that the catalog no longer does,
                // its volumes aged out, is registered again as it was. Not
                // handed over is one absent for `forget_sites_after`
                // (#1619). An explicit reload hands over none.
                for (nod, site) in kept {
                    if !sites.iter().any(|(known, ..)| *known == nod) {
                        sites.push((nod, site.label, Some(site.parameters)));
                    }
                }
                sites.sort_by(|a, b| a.0.cmp(&b.0));
                let mut registered = std::collections::BTreeMap::new();
                if sites.is_empty() {
                    // No sites yet (empty/not-yet-populated source). Register
                    // nothing but DO push a `Degraded` health entry so the
                    // server still boots and waits for the first poll —
                    // matching the geotiff/querydata/grib "no data yet"
                    // convention. The startup guard (main.rs) counts
                    // `status != Failed`, so without this entry an all-empty
                    // PVOL deployment would `exit(1)` on boot. The *reload*
                    // guard counts `status == Ready` instead, so this
                    // placeholder does NOT let a transient empty scan replace
                    // a working registry — see `reload_handler`.
                    tracing::warn!(
                        "Collection '{}': PVOL source has no radar sites yet — no per-site \
                         collections registered. Each site is registered automatically once \
                         a poll finds its volumes.",
                        collection.id
                    );
                    health.push(CollectionHealth {
                        id: collection.id.clone(),
                        engine_type: "odim-volume".into(),
                        status: CollectionStatus::Degraded,
                        error: Some("no radar sites found yet (waiting for .h5 files)".into()),
                    });
                }
                for (nod, label, kept_parameters) in &sites {
                    let site_id = format!("{}-{}", collection.id, nod);

                    // Defence-in-depth against a derived-id collision. NODs
                    // are alphanumeric (so two odim-volume sources can't
                    // derive the same id), but an *inline* `[[collections]]`
                    // entry could be named `{base}-{nod}` by hand. Skip with
                    // an error rather than silently overwriting a registry
                    // entry. NOTE: per-quantity WMS/Maps styles are
                    // snapshotted from `raster_info()` at load — if a poll
                    // later brings in a *new* moment for a site, its layer
                    // falls back to the collection default colormap until the
                    // next `POST /admin/collections/reload` (same load-time
                    // snapshot as GeoTIFF/QueryData; PVOL moment sets are
                    // firmware-dependent, so a reload is required when they
                    // change).
                    if edr_collections.contains_key(&site_id)
                        || map_collections.contains_key(&site_id)
                        || maps_collections.contains_key(&site_id)
                        || tiles_collections.contains_key(&site_id)
                    {
                        tracing::error!(
                            "Collection '{}': per-site id '{site_id}' collides with an \
                             already-registered collection — skipping this site",
                            collection.id
                        );
                        // Counted as registered, so the recovery loop does
                        // not register the source again for it every pass.
                        registered.insert(
                            nod.clone(),
                            RegisteredSite {
                                label: label.clone(),
                                parameters: kept_parameters.clone().unwrap_or_default(),
                                slot: engine.hold_site(nod),
                            },
                        );
                        health.push(CollectionHealth {
                            id: site_id,
                            engine_type: "odim-volume".into(),
                            status: CollectionStatus::Failed,
                            error: Some(
                                "derived id collides with an already-registered collection".into(),
                            ),
                        });
                        continue;
                    }

                    let view = Arc::new(engine.site_view(nod, &site_id));

                    // Per-site collection config: inherit the base
                    // (`apis`, `[wms]` styling, …) and override identity.
                    let mut site_cfg = collection.clone();
                    site_cfg.id = site_id.clone();
                    site_cfg.title = format!("{} — {label}", collection.title);
                    site_cfg.description =
                        format!("{} (radar site {label} / {nod})", collection.description);

                    // Per-site, multi-parameter: one layer per bare quantity.
                    // A kept site, which the catalog no longer holds, keeps
                    // the layers it was registered with.
                    let raster_params = match kept_parameters {
                        Some(parameters) => parameters.clone(),
                        None => {
                            ds_core::map_engine::MapEngine::raster_info(view.as_ref()).parameters
                        }
                    };
                    registered.insert(
                        nod.clone(),
                        RegisteredSite {
                            label: label.clone(),
                            parameters: raster_params.clone(),
                            slot: engine.hold_site(nod),
                        },
                    );

                    if collection.apis.contains(&"edr".to_string()) {
                        edr_engines.insert(
                            site_id.clone(),
                            view.clone() as Arc<dyn ds_core::edr_engine::EdrEngine>,
                        );
                        edr_collections.insert(site_id.clone(), site_cfg.clone());
                        edr_styles.extend(collection_layer_styles(
                            style_ctx,
                            &mut styles_cache,
                            &site_cfg,
                            view.as_ref(),
                            &raster_params,
                            &bundle_index,
                        ));
                    }

                    if collection.apis.contains(&"wms".to_string()) {
                        map_engines.insert(
                            site_id.clone(),
                            view.clone() as Arc<dyn ds_core::map_engine::MapEngine>,
                        );
                        register_point_engine(
                            &mut wms_point_engines,
                            &site_id,
                            view.clone() as Arc<dyn ds_core::edr_engine::EdrEngine>,
                        );
                        map_collections.insert(site_id.clone(), site_cfg.clone());
                        map_styles.extend(collection_layer_styles(
                            style_ctx,
                            &mut styles_cache,
                            &site_cfg,
                            view.as_ref(),
                            &raster_params,
                            &bundle_index,
                        ));
                    }
                    if collection.apis.contains(&"maps".to_string()) {
                        maps_engines.insert(
                            site_id.clone(),
                            view.clone() as Arc<dyn ds_core::map_engine::MapEngine>,
                        );
                        maps_collections.insert(site_id.clone(), site_cfg.clone());
                        maps_styles.extend(collection_layer_styles(
                            style_ctx,
                            &mut styles_cache,
                            &site_cfg,
                            view.as_ref(),
                            &raster_params,
                            &bundle_index,
                        ));
                    }
                    if collection.apis.contains(&"tiles".to_string()) {
                        tiles_engines.insert(
                            site_id.clone(),
                            view.clone() as Arc<dyn ds_core::map_engine::MapEngine>,
                        );
                        tiles_collections.insert(site_id.clone(), site_cfg.clone());
                        tiles_styles.extend(collection_layer_styles(
                            style_ctx,
                            &mut styles_cache,
                            &site_cfg,
                            view.as_ref(),
                            &raster_params,
                            &bundle_index,
                        ));
                    }
                    // From the registries this site entered above, not from
                    // `apis`: "features" registers the network inventory
                    // under the source id, never the site.
                    let site_page = volume_collection_page(
                        &site_id,
                        maps_collections.contains_key(&site_id)
                            || tiles_collections.contains_key(&site_id),
                        edr_collections.contains_key(&site_id),
                    );
                    if let Some(page) = &site_page {
                        feature_collection_pages.insert(site_id.clone(), page.clone());
                    }
                    if collection.apis.contains(&"3dtiles".to_string()) {
                        volume_engines.insert(
                            site_id.clone(),
                            view.clone() as Arc<dyn ds_core::volume::VolumeEngine>,
                        );
                        volume_collections.insert(site_id.clone(), site_cfg.clone());
                        // Paint each quantity as its WMS/Maps/Tiles layer does
                        // (the same cached resolution), so the 3D legend and
                        // filter speak the quantity's own unit (#1137).
                        let layer_styles = collection_layer_styles(
                            style_ctx,
                            &mut styles_cache,
                            &site_cfg,
                            view.as_ref(),
                            &raster_params,
                            &bundle_index,
                        );
                        volume_quantity_styles.insert(
                            site_id.clone(),
                            api_3dtiles::quantity_styles(&site_id, &raster_params, &layer_styles),
                        );
                        if let Some(page) = site_page {
                            volume_collection_pages.insert(site_id.clone(), page);
                        }
                    }

                    if kept_parameters.is_some() {
                        info!(
                            "Collection '{}': kept per-site radar collection '{site_id}' \
                             ({label}), whose volumes the catalog no longer holds",
                            collection.id
                        );
                    } else {
                        info!(
                            "Collection '{}': wired per-site radar collection '{site_id}' ({label})",
                            collection.id
                        );
                    }
                    health.push(CollectionHealth {
                        id: site_id,
                        engine_type: "odim-volume".into(),
                        status: CollectionStatus::Ready,
                        error: None,
                    });
                }
                pvol_sites.insert(collection.id.clone(), registered);

                // Network site inventory as an OGC API - Features collection
                // under the (model-B-freed) base id: the owning engine — not
                // the per-site views — implements `FeatureEngine`, projecting
                // its shared `by_site_meta` into one Point Feature per site.
                // Registered whenever `apis` includes "features", regardless of
                // site count (an empty inventory is a valid empty
                // FeatureCollection, unlike EDR's empty PointSeries). The base
                // config supplies the collection title/description (the network
                // name); the per-site EDR/WMS/etc. collections use `{base}-{nod}`,
                // so the base id is free of those registries.
                if collection.apis.contains(&"features".to_string()) {
                    // Defence-in-depth: the base id must not already name a
                    // collection in ANY registry (e.g. a hand-written inline
                    // collection, or a `{base}-{nod}` per-site id derived from
                    // another odim-volume source). Mirrors the per-site guard
                    // above so the same id can't mean different things across
                    // the EDR / Map / Features services.
                    if feature_collections.contains_key(&collection.id)
                        || edr_collections.contains_key(&collection.id)
                        || map_collections.contains_key(&collection.id)
                        || maps_collections.contains_key(&collection.id)
                        || tiles_collections.contains_key(&collection.id)
                        || tiles_feature_collections.contains_key(&collection.id)
                    {
                        // Log only — no health entry. The id already belongs to
                        // whatever registered it first (which pushed its own
                        // entry), so a second, contradictory `Failed` entry for
                        // the same id would corrupt `/health` and trip "any
                        // Failed" alerts. Only the network-level Features
                        // inventory is skipped; the per-site EDR/WMS/Maps/Tiles
                        // collections registered above are unaffected.
                        tracing::error!(
                            "Collection '{}': base id already registered as another collection \
                             — skipping only the radar-site Features inventory; the per-site \
                             collections are unaffected",
                            collection.id
                        );
                    } else {
                        feature_engines.insert(
                            collection.id.clone(),
                            engine.clone() as Arc<dyn ds_core::feature_engine::FeatureEngine>,
                        );
                        feature_collections.insert(collection.id.clone(), collection.clone());
                        info!(
                            "Collection '{}': wired radar-site inventory Features collection ({} site(s))",
                            collection.id,
                            sites.len()
                        );
                        // Only mark Ready when there are sites: the empty-source
                        // case already pushed a `Degraded` entry for this id
                        // above, so a second entry would contradict it. The
                        // inventory is still registered (an empty
                        // FeatureCollection is valid) and fills on the next poll.
                        if !sites.is_empty() {
                            health.push(CollectionHealth {
                                id: collection.id.clone(),
                                engine_type: "odim-volume".into(),
                                status: CollectionStatus::Ready,
                                error: None,
                            });
                        }
                    }
                }
            }
            "cap" => {
                let cap_config = match collection.cap.as_ref() {
                    Some(c) => c,
                    None => {
                        tracing::error!(
                            "Collection '{}': engine_type 'cap' but missing [collections.cap] config, skipping",
                            collection.id
                        );
                        health.push(CollectionHealth {
                            id: collection.id.clone(),
                            engine_type: "cap".into(),
                            status: CollectionStatus::Failed,
                            error: Some("missing [collections.cap] config".into()),
                        });
                        continue;
                    }
                };

                let engine = match engine_reuse.take_cap(&collection.id) {
                    Some(e) => {
                        info!(
                            "Collection '{}': config unchanged — reusing live engine",
                            collection.id
                        );
                        e
                    }
                    None => match engine_cap::CapEngine::new_with_state(
                        cap_config,
                        &collection.id,
                        state_store(),
                    ) {
                        Ok(e) => Arc::new(e),
                        Err(e) => {
                            tracing::error!(
                                "Collection '{}': failed to initialize CAP engine: {}",
                                collection.id,
                                e
                            );
                            health.push(CollectionHealth {
                                id: collection.id.clone(),
                                engine_type: "cap".into(),
                                status: CollectionStatus::Failed,
                                error: Some(format!("{e}")),
                            });
                            continue;
                        }
                    },
                };
                // Reused or new, it learns into the server's one registry.
                engine.learn_records_into(discovery.learned().clone());
                engines_by_id.insert(collection.id.clone(), EngineHandle::Cap(engine.clone()));

                cap_engines.push(engine.clone());

                if collection.apis.contains(&"features".to_string()) {
                    feature_engines.insert(
                        collection.id.clone(),
                        engine.clone() as Arc<dyn ds_core::feature_engine::FeatureEngine>,
                    );
                    feature_collections.insert(collection.id.clone(), collection.clone());
                    info!("Collection '{}': wired to Features API", collection.id);
                }
                if collection.apis.contains(&"wms".to_string()) {
                    map_engines.insert(
                        collection.id.clone(),
                        engine.clone() as Arc<dyn ds_core::map_engine::MapEngine>,
                    );
                    map_collections.insert(collection.id.clone(), collection.clone());
                    map_styles.extend(collection_layer_styles(
                        style_ctx,
                        &mut styles_cache,
                        collection,
                        engine.as_ref(),
                        &[],
                        &bundle_index,
                    ));
                    info!("Collection '{}': wired to WMS API", collection.id);
                }
                if collection.apis.contains(&"maps".to_string()) {
                    maps_engines.insert(
                        collection.id.clone(),
                        engine.clone() as Arc<dyn ds_core::map_engine::MapEngine>,
                    );
                    maps_collections.insert(collection.id.clone(), collection.clone());
                    maps_styles.extend(collection_layer_styles(
                        style_ctx,
                        &mut styles_cache,
                        collection,
                        engine.as_ref(),
                        &[],
                        &bundle_index,
                    ));
                    info!("Collection '{}': wired to Maps API", collection.id);
                }
                if collection.apis.contains(&"tiles".to_string()) {
                    tiles_feature_engines.insert(
                        collection.id.clone(),
                        engine.clone() as Arc<dyn ds_core::feature_engine::FeatureEngine>,
                    );
                    tiles_feature_collections.insert(collection.id.clone(), collection.clone());
                    tiles_engines.insert(
                        collection.id.clone(),
                        engine.clone() as Arc<dyn ds_core::map_engine::MapEngine>,
                    );
                    tiles_collections.insert(collection.id.clone(), collection.clone());
                    tiles_styles.extend(collection_layer_styles(
                        style_ctx,
                        &mut styles_cache,
                        collection,
                        engine.as_ref(),
                        &[],
                        &bundle_index,
                    ));
                    info!("Collection '{}': wired to Tiles API", collection.id);
                }

                // Ready once the first load *succeeded*, even with zero alerts —
                // a reachable CAP source can legitimately have no active alerts.
                // Live health tracks pull-source acquisition failures/recovery,
                // or the broker session in WIS2 mode; the health handler keeps
                // overriding the boot snapshot at runtime.
                let (status, error) = match engine.live_health() {
                    Some(ds_core::health::LiveStatus::Ready) => (CollectionStatus::Ready, None),
                    Some(live) => (CollectionStatus::Degraded, live.degraded_reason()),
                    None if engine.is_loaded() => (CollectionStatus::Ready, None),
                    None => (
                        CollectionStatus::Degraded,
                        Some("initial load failed (will retry on poll)".into()),
                    ),
                };
                health.push(CollectionHealth {
                    id: collection.id.clone(),
                    engine_type: "cap".into(),
                    status,
                    error,
                });
            }
            "bufr" => {
                let bufr_config = match collection.bufr.as_ref() {
                    Some(c) => c,
                    None => {
                        tracing::error!(
                            "Collection '{}': engine_type 'bufr' but missing [collections.bufr] config, skipping",
                            collection.id
                        );
                        health.push(CollectionHealth {
                            id: collection.id.clone(),
                            engine_type: "bufr".into(),
                            status: CollectionStatus::Failed,
                            error: Some("missing [collections.bufr] config".into()),
                        });
                        continue;
                    }
                };

                let engine = match engine_reuse.take_bufr(&collection.id) {
                    Some(e) => {
                        info!(
                            "Collection '{}': config unchanged — reusing live engine",
                            collection.id
                        );
                        e
                    }
                    None => match engine_bufr::BufrEngine::new_with_state(
                        bufr_config,
                        &collection.id,
                        state_store(),
                    ) {
                        Ok(e) => Arc::new(e),
                        Err(e) => {
                            tracing::error!(
                                "Collection '{}': failed to initialize BUFR engine: {}",
                                collection.id,
                                e
                            );
                            health.push(CollectionHealth {
                                id: collection.id.clone(),
                                engine_type: "bufr".into(),
                                status: CollectionStatus::Failed,
                                error: Some(format!("{e}")),
                            });
                            continue;
                        }
                    },
                };
                engine.learn_records_into(discovery.learned().clone());
                engines_by_id.insert(collection.id.clone(), EngineHandle::Bufr(engine.clone()));
                bufr_engines.push(engine.clone());

                if collection.apis.contains(&"edr".to_string()) {
                    edr_engines.insert(
                        collection.id.clone(),
                        engine.clone() as Arc<dyn ds_core::edr_engine::EdrEngine>,
                    );
                    edr_collections.insert(collection.id.clone(), collection.clone());
                    info!("Collection '{}': wired to EDR API", collection.id);
                }
                if collection.apis.contains(&"features".to_string()) {
                    feature_engines.insert(
                        collection.id.clone(),
                        engine.clone() as Arc<dyn ds_core::feature_engine::FeatureEngine>,
                    );
                    feature_collections.insert(collection.id.clone(), collection.clone());
                    info!("Collection '{}': wired to Features API", collection.id);
                }
                wire_station_layers!(collection, engine);

                // Ready once the source has been scanned successfully — even
                // with zero reports (an empty directory is a valid, quiet
                // source); `health_handler` keeps the live status current.
                let (status, error) = match engine.live_health() {
                    Some(ds_core::health::LiveStatus::Ready) => (CollectionStatus::Ready, None),
                    Some(live) => (CollectionStatus::Degraded, live.degraded_reason()),
                    None if engine.is_loaded() => (CollectionStatus::Ready, None),
                    None => (
                        CollectionStatus::Degraded,
                        Some("initial scan failed (will retry on poll)".into()),
                    ),
                };
                let (stations, reports) = engine.gauges();
                info!(
                    "Collection '{}': bufr holds {stations} station(s), {reports} report(s)",
                    collection.id
                );
                health.push(CollectionHealth {
                    id: collection.id.clone(),
                    engine_type: "bufr".into(),
                    status,
                    error,
                });
            }
            "postgis" => {
                let postgis_cfg = match collection.postgis.as_ref() {
                    Some(c) => c,
                    None => {
                        tracing::error!(
                            "Collection '{}': engine_type 'postgis' but missing [collections.postgis] config, skipping",
                            collection.id
                        );
                        health.push(CollectionHealth {
                            id: collection.id.clone(),
                            engine_type: "postgis".into(),
                            status: CollectionStatus::Failed,
                            error: Some("missing [collections.postgis] config".into()),
                        });
                        continue;
                    }
                };

                let (engine, status, status_err) = match engine_reuse.take_postgis(&collection.id) {
                    Some(engine) => {
                        info!(
                            "Collection '{}': config unchanged — reusing live engine",
                            collection.id
                        );
                        // No bootstrap probe on reuse: the engine's background
                        // ping owns liveness. `None` (no ping completed yet)
                        // keeps the optimistic seed — the engine was accepted
                        // by a previous load.
                        let (status, err) = postgis_load_status(engine.live_health());
                        (engine, status, err)
                    }
                    None => {
                        let validated = match engine_postgis::config::PostgisEngineConfig::resolve(
                            postgis_cfg,
                        ) {
                            Ok(v) => {
                                if v.dsn_was_literal {
                                    tracing::warn!(
                                        collection = %collection.id,
                                        "postgis DSN is a literal URL in config (MC_ALLOW_INLINE_DB_URL=1); \
                                         use an env var in production — literal URLs end up in config \
                                         artifacts and git history."
                                    );
                                }
                                Arc::new(v)
                            }
                            Err(e) => {
                                tracing::error!(
                                    "Collection '{}': postgis config resolve failed: {}",
                                    collection.id,
                                    e
                                );
                                health.push(CollectionHealth {
                                    id: collection.id.clone(),
                                    engine_type: "postgis".into(),
                                    status: CollectionStatus::Failed,
                                    error: Some(format!("{e}")),
                                });
                                continue;
                            }
                        };

                        // The registry was seeded with every reused postgis
                        // engine's pool above, so a rebuilt collection on a
                        // shared DSN joins the live pool instead of opening
                        // a second one.
                        let pool_size = std::num::NonZeroU32::new(validated.pool_size)
                            .unwrap_or_else(engine_postgis::pool::default_pool_size);
                        let pool = match scope.pools {
                            Some(shared) => shared
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .get_or_create(&validated.dsn, pool_size),
                            None => pool_registry.get_or_create(&validated.dsn, pool_size),
                        };
                        let pool = match pool {
                            Ok(p) => p,
                            Err(e) => {
                                tracing::error!(
                                    "Collection '{}': pool acquire failed: {}",
                                    collection.id,
                                    e
                                );
                                health.push(CollectionHealth {
                                    id: collection.id.clone(),
                                    engine_type: "postgis".into(),
                                    status: CollectionStatus::Failed,
                                    error: Some(format!("{e}")),
                                });
                                continue;
                            }
                        };

                        let engine = Arc::new(engine_postgis::PostgisEngine::new(
                            collection.id.clone(),
                            validated.clone(),
                            pool,
                        ));

                        // Bootstrap metadata synchronously. Failure ⇒ degraded
                        // status; the engine still gets wired in so requests
                        // can retry once the DB is reachable.
                        let refresh_result = match tokio::runtime::Handle::try_current() {
                            Ok(handle) => {
                                let e = engine.clone();
                                tokio::task::block_in_place(|| {
                                    handle.block_on(async move { e.refresh_metadata().await })
                                })
                            }
                            Err(_) => tokio::runtime::Builder::new_current_thread()
                                .enable_all()
                                .build()
                                .expect("build tokio runtime")
                                .block_on(async { engine.refresh_metadata().await }),
                        };

                        let (status, status_err) = match &refresh_result {
                            Ok(()) => {
                                use ds_core::edr_engine::EdrEngine as _;
                                info!(
                                    "Collection '{}': postgis engine ready ({} stations, {} parameters)",
                                    collection.id,
                                    engine.get_locations().map(|l| l.len()).unwrap_or(0),
                                    engine.get_parameters().len()
                                );
                                // No ping has run yet: the only live verdict
                                // here is a cut station list, which stays out
                                // of the load snapshot (`postgis_load_status`).
                                postgis_load_status(engine.live_health())
                            }
                            Err(e) => {
                                tracing::warn!(
                                    "Collection '{}': initial metadata refresh failed: {} (serving degraded)",
                                    collection.id,
                                    e
                                );
                                (CollectionStatus::Degraded, Some(format!("{e}")))
                            }
                        };
                        (engine, status, status_err)
                    }
                };
                engines_by_id.insert(collection.id.clone(), EngineHandle::Postgis(engine.clone()));
                if engine.config().events().is_some() {
                    event_sources.insert(
                        collection.id.clone(),
                        engine.clone() as Arc<dyn ds_core::events::EventSource>,
                    );
                }

                // Raster surfaces: the events shape's age-colored lightning
                // layer (#504), and a station shape's symbol layers (#1063)
                // when opted in (`station_map_wiring`). Station shapes keep
                // the MVT feature-tile path.
                let is_events = engine.config().events().is_some();
                let wiring = station_map_wiring(collection);
                let layer_params = if wiring.station_layers {
                    use ds_core::map_engine::MapEngine as _;
                    engine.raster_info_shared().parameters.clone()
                } else {
                    Vec::new()
                };
                if wiring.station_layers {
                    // Every load, built or reused: a reload can change the
                    // styles without changing the collection.
                    let styles = collection_layer_styles(
                        style_ctx,
                        &mut styles_cache,
                        collection,
                        engine.as_ref(),
                        &layer_params,
                        &bundle_index,
                    );
                    engine.set_station_symbols(station_symbols(
                        &styles,
                        &collection.id,
                        &layer_params,
                    ));
                }
                if collection.apis.contains(&"edr".to_string()) {
                    edr_engines.insert(
                        collection.id.clone(),
                        engine.clone() as Arc<dyn ds_core::edr_engine::EdrEngine>,
                    );
                    edr_collections.insert(collection.id.clone(), collection.clone());
                    if is_events {
                        edr_styles.extend(collection_layer_styles(
                            style_ctx,
                            &mut styles_cache,
                            collection,
                            engine.as_ref(),
                            &[],
                            &bundle_index,
                        ));
                    }
                }
                if collection.apis.contains(&"features".to_string()) {
                    feature_engines.insert(
                        collection.id.clone(),
                        engine.clone() as Arc<dyn ds_core::feature_engine::FeatureEngine>,
                    );
                    feature_collections.insert(collection.id.clone(), collection.clone());
                }
                if wiring.raster_apis.contains(&"wms") {
                    map_engines.insert(
                        collection.id.clone(),
                        engine.clone() as Arc<dyn ds_core::map_engine::MapEngine>,
                    );
                    // A station marker shows the latest value within
                    // max_age, which the EDR position query does not
                    // answer: station layers are not queryable (#1063).
                    if is_events {
                        register_point_engine(
                            &mut wms_point_engines,
                            &collection.id,
                            engine.clone() as Arc<dyn ds_core::edr_engine::EdrEngine>,
                        );
                    }
                    map_collections.insert(collection.id.clone(), collection.clone());
                    map_styles.extend(collection_layer_styles(
                        style_ctx,
                        &mut styles_cache,
                        collection,
                        engine.as_ref(),
                        &layer_params,
                        &bundle_index,
                    ));
                    info!("Collection '{}': wired to WMS API", collection.id);
                }
                if wiring.raster_apis.contains(&"maps") {
                    maps_engines.insert(
                        collection.id.clone(),
                        engine.clone() as Arc<dyn ds_core::map_engine::MapEngine>,
                    );
                    maps_collections.insert(collection.id.clone(), collection.clone());
                    maps_styles.extend(collection_layer_styles(
                        style_ctx,
                        &mut styles_cache,
                        collection,
                        engine.as_ref(),
                        &layer_params,
                        &bundle_index,
                    ));
                    info!("Collection '{}': wired to Maps API", collection.id);
                }
                if wiring.raster_apis.contains(&"tiles") {
                    tiles_engines.insert(
                        collection.id.clone(),
                        engine.clone() as Arc<dyn ds_core::map_engine::MapEngine>,
                    );
                    tiles_collections.insert(collection.id.clone(), collection.clone());
                    tiles_styles.extend(collection_layer_styles(
                        style_ctx,
                        &mut styles_cache,
                        collection,
                        engine.as_ref(),
                        &layer_params,
                        &bundle_index,
                    ));
                    info!(
                        "Collection '{}': wired to Tiles API (raster)",
                        collection.id
                    );
                }
                if wiring.vector_tiles {
                    tiles_feature_engines.insert(
                        collection.id.clone(),
                        engine.clone() as Arc<dyn ds_core::feature_engine::FeatureEngine>,
                    );
                    tiles_feature_collections.insert(collection.id.clone(), collection.clone());
                }
                postgis_engines.push(engine);
                health.push(CollectionHealth {
                    id: collection.id.clone(),
                    engine_type: "postgis".into(),
                    status,
                    error: status_err,
                });
            }
            // Derived collections defer to the second pass below, after all
            // base engines exist (#522).
            "nowcast" => {
                nowcast_pending.push(collection);
            }
            "station-grid" => {
                station_grid_pending.push(collection);
            }
            "period" => {
                period_pending.push(collection);
            }
            other => {
                tracing::error!(
                    "Collection '{}': unknown engine type '{}', skipping",
                    collection.id,
                    other
                );
                health.push(CollectionHealth {
                    id: collection.id.clone(),
                    engine_type: other.to_string(),
                    status: CollectionStatus::Failed,
                    error: Some(format!("unknown engine type '{other}'")),
                });
                continue;
            }
        }
    }

    // ------------------------------------------------------------------
    // Second pass: derived nowcast collections (#522). Every base engine
    // now exists; snapshot the raster-engine lookup BEFORE constructing any
    // nowcast engine, so a nowcast can wrap any base collection but never
    // another nowcast (chaining extrapolations compounds error and the
    // derived engine's poll cadence assumptions).
    // ------------------------------------------------------------------
    // An earlier load's base engines too (#317): the startup load builds
    // each collection on its own.
    let mut base_raster_engines: HashMap<String, Arc<dyn ds_core::map_engine::MapEngine>> =
        scope.built.rasters.clone();
    base_raster_engines.extend(
        map_engines
            .iter()
            .chain(maps_engines.iter())
            .chain(tiles_engines.iter())
            .map(|(id, e)| (id.clone(), e.clone())),
    );
    // Same reasoning for impact sources: snapshot BEFORE the loop, so
    // resolution cannot depend on config declaration order. Nowcast engines
    // are themselves `FeatureEngine`s and get inserted into `feature_engines`
    // as this loop runs — resolving against the live map would make
    // `impact_source = "<another nowcast>"` succeed or fail depending purely
    // on which collection happened to be declared first.
    let mut base_feature_engines: HashMap<String, Arc<dyn ds_core::feature_engine::FeatureEngine>> =
        scope.built.features.clone();
    base_feature_engines.extend(
        feature_engines
            .iter()
            .map(|(id, e)| (id.clone(), e.clone())),
    );
    // Lightning and radar sources an earlier load built (#317).
    for (id, handle) in &scope.built.engines {
        if let EngineHandle::Postgis(engine) = handle {
            if engine.config().events().is_some() {
                event_sources
                    .entry(id.clone())
                    .or_insert_with(|| engine.clone() as Arc<dyn ds_core::events::EventSource>);
            }
        }
    }
    // Radar-site sources for the beam-geometry join (#642): every
    // polar-volume network engine, keyed by its base collection id. Built
    // from `odim_volume_engines`, which both the fresh and the reuse arms
    // fill, so a reload keeps the wiring resolvable.
    let radar_site_sources: HashMap<String, Arc<dyn ds_core::radar_sites::RadarSiteSource>> = scope
        .built
        .engines
        .values()
        .filter_map(|handle| match handle {
            EngineHandle::OdimVolume(e) => Some(e),
            _ => None,
        })
        .chain(odim_volume_engines.iter())
        .map(|e| {
            (
                e.collection_id().to_string(),
                e.clone() as Arc<dyn ds_core::radar_sites::RadarSiteSource>,
            )
        })
        .collect();
    for collection in nowcast_pending {
        let mut fail = |error: String| {
            tracing::error!("Collection '{}': {error}, skipping", collection.id);
            health.push(CollectionHealth {
                id: collection.id.clone(),
                engine_type: "nowcast".into(),
                status: CollectionStatus::Failed,
                error: Some(error),
            });
        };
        if let Some(error) = id_taken!(&collection.id) {
            fail(error);
            continue;
        }
        let Some(nowcast_config) = collection.nowcast.as_ref() else {
            fail("missing [collections.nowcast] config".into());
            continue;
        };
        if scope
            .all
            .iter()
            .any(|c| c.id == nowcast_config.source && c.engine_type == "nowcast")
        {
            fail(format!(
                "nowcast source '{}' is itself a nowcast collection (chaining is not supported)",
                nowcast_config.source
            ));
            continue;
        }
        let Some(source) = base_raster_engines.get(&nowcast_config.source) else {
            fail(format!(
                "nowcast source collection '{}' not found (it must exist in the same config \
                 and have at least one of wms/maps/tiles in its `apis`)",
                nowcast_config.source
            ));
            continue;
        };
        // Always validate the complete new dependency set, even for a reuse
        // candidate. Building this lightweight wrapper performs no generation
        // or remote source fetch, and does not mutate the live wrapper.
        let engine = match engine_nowcast::NowcastEngine::new(
            &collection.id,
            &nowcast_config.source,
            source.clone(),
            nowcast_config,
        ) {
            Ok(e) => e,
            Err(e) => {
                fail(format!("failed to initialize nowcast engine: {e}"));
                continue;
            }
        };
        // Lightning join (#549): a named source must exist and be an
        // events-shape postgis collection in the same config — failing the
        // collection beats silently serving cells without flash data.
        let engine = match nowcast_config.lightning_source.as_deref() {
            Some(src_id) => match event_sources.get(src_id) {
                Some(events) => engine.with_lightning_source(events.clone()),
                None => {
                    fail(format!(
                        "lightning_source '{src_id}' not found or not an events-shape postgis \
                         collection (it must be defined in the same config)"
                    ));
                    continue;
                }
            },
            None => engine,
        };
        // Impact context (named areas a cell is over / heading
        // toward): a named source must exist and be wired to the
        // Features API in the same config. Same stance as the
        // lightning join — failing the collection beats silently
        // serving cells with an inert `impact` significance term.
        let engine = match nowcast_config.impact_source.as_deref() {
            Some(src_id) => match base_feature_engines.get(src_id) {
                Some(areas) => engine.with_impact_source(
                    areas.clone(),
                    &nowcast_config.impact_name_property,
                    nowcast_config.impact_weight_property.as_deref(),
                ),
                // Name the nowcast case specifically: resolving
                // against the pre-pass snapshot makes it fail
                // deterministically, but "not found" would be a
                // baffling message for a collection the operator can
                // see in their own config.
                None if scope
                    .all
                    .iter()
                    .any(|c| c.id == src_id && c.engine_type == "nowcast") =>
                {
                    fail(format!(
                        "impact_source '{src_id}' is a nowcast collection; impact areas \
                         must be a non-derived Features collection (tracked cells are \
                         points, not areas)"
                    ));
                    continue;
                }
                None => {
                    fail(format!(
                        "impact_source '{src_id}' not found or not wired to the Features \
                         API (it must be defined in the same config with \"features\" in \
                         its apis)"
                    ));
                    continue;
                }
            },
            None => engine,
        };
        // Beam geometry (#642): a named radar source must be a
        // polar-volume collection in the same config. Same stance as
        // the other two joins.
        let engine = match nowcast_config.radar_source.as_deref() {
            Some(src_id) => match radar_site_sources.get(src_id) {
                Some(sites) => engine.with_radar_source(sites.clone()),
                None => {
                    fail(format!(
                        "radar_source '{src_id}' not found or not an odim-volume \
                         collection (it must be defined in the same config)"
                    ));
                    continue;
                }
            },
            None => engine,
        };
        let engine = match engine_reuse.take_nowcast(&collection.id) {
            Some(live) => match live.prepare_dependency_update(&engine) {
                Some(update) => {
                    nowcast_dependency_updates.push(update);
                    info!(
                        "Collection '{}': compatible reload — preserving nowcast history",
                        collection.id
                    );
                    live
                }
                None => Arc::new(engine),
            },
            None => Arc::new(engine),
        };
        engines_by_id.insert(collection.id.clone(), EngineHandle::Nowcast(engine.clone()));
        nowcast_engines.push(engine.clone());

        // EDR serves the per-generation motion field (#661) — the block
        // vectors in m/s, generations as instances. No styles: the product
        // is a vector field, not a colourised layer.
        if collection.apis.contains(&"edr".to_string()) {
            edr_engines.insert(
                collection.id.clone(),
                engine.clone() as Arc<dyn ds_core::edr_engine::EdrEngine>,
            );
            edr_collections.insert(collection.id.clone(), collection.clone());
            info!("Collection '{}': wired to EDR API", collection.id);
        }
        if collection.apis.contains(&"wms".to_string()) {
            map_engines.insert(
                collection.id.clone(),
                engine.clone() as Arc<dyn ds_core::map_engine::MapEngine>,
            );
            register_point_engine(
                &mut wms_point_engines,
                &collection.id,
                engine.clone() as Arc<dyn ds_core::edr_engine::EdrEngine>,
            );
            map_collections.insert(collection.id.clone(), collection.clone());
            map_styles.extend(collection_layer_styles(
                style_ctx,
                &mut styles_cache,
                collection,
                engine.as_ref(),
                &[],
                &bundle_index,
            ));
            info!("Collection '{}': wired to WMS API", collection.id);
        }
        if collection.apis.contains(&"maps".to_string()) {
            maps_engines.insert(
                collection.id.clone(),
                engine.clone() as Arc<dyn ds_core::map_engine::MapEngine>,
            );
            maps_collections.insert(collection.id.clone(), collection.clone());
            maps_styles.extend(collection_layer_styles(
                style_ctx,
                &mut styles_cache,
                collection,
                engine.as_ref(),
                &[],
                &bundle_index,
            ));
            info!("Collection '{}': wired to Maps API", collection.id);
        }
        if collection.apis.contains(&"tiles".to_string()) {
            tiles_engines.insert(
                collection.id.clone(),
                engine.clone() as Arc<dyn ds_core::map_engine::MapEngine>,
            );
            tiles_collections.insert(collection.id.clone(), collection.clone());
            tiles_styles.extend(collection_layer_styles(
                style_ctx,
                &mut styles_cache,
                collection,
                engine.as_ref(),
                &[],
                &bundle_index,
            ));
            info!("Collection '{}': wired to Tiles API", collection.id);
        }

        if collection.apis.contains(&"features".to_string()) {
            feature_engines.insert(
                collection.id.clone(),
                engine.clone() as Arc<dyn ds_core::feature_engine::FeatureEngine>,
            );
            feature_collections.insert(collection.id.clone(), collection.clone());
            info!("Collection '{}': wired to Features API", collection.id);
        }

        // A fresh nowcast starts degraded: the first generation needs the
        // source's initial data plus one poll cycle. A reused engine keeps
        // its generated frames and stays Ready.
        let has_data = engine.has_data();
        health.push(CollectionHealth {
            id: collection.id.clone(),
            engine_type: "nowcast".into(),
            status: if has_data {
                CollectionStatus::Ready
            } else {
                CollectionStatus::Degraded
            },
            error: if has_data {
                None
            } else {
                Some("waiting for first nowcast generation".into())
            },
        });
        info!(
            "Collection '{}': nowcast wrapping '{}'",
            collection.id, nowcast_config.source
        );
    }

    // ------------------------------------------------------------------
    // Third pass: station grids (#1082), over the station collections the
    // passes above built. Only a CSV, BUFR or PostGIS stations engine is a
    // source, so a grid never grids a derived collection.
    // ------------------------------------------------------------------
    for collection in station_grid_pending {
        let mut fail = |error: String| {
            tracing::error!("Collection '{}': {error}, skipping", collection.id);
            health.push(CollectionHealth {
                id: collection.id.clone(),
                engine_type: "station-grid".into(),
                status: CollectionStatus::Failed,
                error: Some(error),
            });
        };
        if let Some(error) = id_taken!(&collection.id) {
            fail(error);
            continue;
        }
        let Some(grid_config) = collection.station_grid.as_ref() else {
            fail("missing [collections.station_grid] config".into());
            continue;
        };
        let Some(source) = engines_by_id
            .get(&grid_config.source)
            .or_else(|| scope.built.engines.get(&grid_config.source))
            .and_then(EngineHandle::station_source)
        else {
            fail(format!(
                "station_grid source '{}' not found or not a station collection (csv, bufr \
                 or postgis stations defined in the same config)",
                grid_config.source
            ));
            continue;
        };
        // The terrain, the mask and the station inventory (#1206).
        let aux = match station_grid_auxiliary(
            grid_config,
            &|id| {
                engines_by_id
                    .get(id)
                    .or_else(|| scope.built.engines.get(id))
                    .cloned()
            },
            scope.all,
        ) {
            Ok(aux) => aux,
            Err(e) => {
                fail(e);
                continue;
            }
        };
        let engine = match engine_reuse.take_station_grid(&collection.id) {
            Some(live) => live,
            None => match engine_station_grid::StationGridEngine::new_with(
                &collection.id,
                &grid_config.source,
                source,
                grid_config,
                aux,
            ) {
                Ok(engine) => Arc::new(engine),
                Err(e) => {
                    fail(format!("failed to initialize station-grid engine: {e}"));
                    continue;
                }
            },
        };
        engines_by_id.insert(
            collection.id.clone(),
            EngineHandle::StationGrid(engine.clone()),
        );
        station_grid_engines.push(engine.clone());

        // Every API's collection description says how the grids are made.
        let mut described = collection.clone();
        described.description = match described.description.trim() {
            "" => engine.provenance().to_string(),
            own => format!("{own} {}", engine.provenance()),
        };
        let parameters = ds_core::map_engine::MapEngine::raster_info(engine.as_ref()).parameters;
        let mut styles = || {
            collection_layer_styles(
                style_ctx,
                &mut styles_cache,
                collection,
                engine.as_ref(),
                &parameters,
                &bundle_index,
            )
        };
        if collection.apis.contains(&"edr".to_string()) {
            edr_engines.insert(
                collection.id.clone(),
                engine.clone() as Arc<dyn ds_core::edr_engine::EdrEngine>,
            );
            edr_collections.insert(collection.id.clone(), described.clone());
            edr_styles.extend(styles());
            info!("Collection '{}': wired to EDR API", collection.id);
        }
        if collection.apis.contains(&"wms".to_string()) {
            map_engines.insert(
                collection.id.clone(),
                engine.clone() as Arc<dyn ds_core::map_engine::MapEngine>,
            );
            register_point_engine(
                &mut wms_point_engines,
                &collection.id,
                engine.clone() as Arc<dyn ds_core::edr_engine::EdrEngine>,
            );
            map_collections.insert(collection.id.clone(), described.clone());
            map_styles.extend(styles());
            info!("Collection '{}': wired to WMS API", collection.id);
        }
        if collection.apis.contains(&"maps".to_string()) {
            maps_engines.insert(
                collection.id.clone(),
                engine.clone() as Arc<dyn ds_core::map_engine::MapEngine>,
            );
            maps_collections.insert(collection.id.clone(), described.clone());
            maps_styles.extend(styles());
            info!("Collection '{}': wired to Maps API", collection.id);
        }
        if collection.apis.contains(&"tiles".to_string()) {
            tiles_engines.insert(
                collection.id.clone(),
                engine.clone() as Arc<dyn ds_core::map_engine::MapEngine>,
            );
            tiles_collections.insert(collection.id.clone(), described.clone());
            tiles_styles.extend(styles());
            info!("Collection '{}': wired to Tiles API", collection.id);
        }
        // Features: the leave-one-out residual of each station (#1206).
        if collection.apis.contains(&"features".to_string()) {
            feature_engines.insert(
                collection.id.clone(),
                engine.clone() as Arc<dyn ds_core::feature_engine::FeatureEngine>,
            );
            feature_collections.insert(collection.id.clone(), described.clone());
            info!("Collection '{}': wired to Features API", collection.id);
        }

        // Without an analysis time yet (a WIS2 source that has heard
        // nothing) the collection is degraded until the poll finds one.
        let has_data = engine.has_data();
        health.push(CollectionHealth {
            id: collection.id.clone(),
            engine_type: "station-grid".into(),
            status: if has_data {
                CollectionStatus::Ready
            } else {
                CollectionStatus::Degraded
            },
            error: (!has_data).then(|| {
                engine.waiting_for().unwrap_or_else(|| {
                    format!(
                        "waiting for the first observations of '{}'",
                        grid_config.source
                    )
                })
            }),
        });
        info!(
            "Collection '{}': station grid over '{}'",
            collection.id, grid_config.source
        );
    }

    // ------------------------------------------------------------------
    // Fourth pass: period products (#1379), rolling-window statistics over
    // a gridded observation collection the passes above built: a base
    // raster, or a station grid. Never over a nowcast (forecast frames) or
    // another period collection.
    // ------------------------------------------------------------------
    for collection in period_pending {
        let mut fail = |error: String| {
            tracing::error!("Collection '{}': {error}, skipping", collection.id);
            health.push(CollectionHealth {
                id: collection.id.clone(),
                engine_type: "period".into(),
                status: CollectionStatus::Failed,
                error: Some(error),
            });
        };
        if let Some(error) = id_taken!(&collection.id) {
            fail(error);
            continue;
        }
        let Some(period_config) = collection.period.as_ref() else {
            fail("missing [collections.period] config".into());
            continue;
        };
        // An ODIM composite reads undetect (scanned, no echo) and masked
        // cells as nodata, the same as unscanned ones: a cell dry all window
        // would be null instead of 0 mm, `mean` would average rainy frames
        // only, and coverage would count dry frames as gaps. Refused until
        // the source API tells undetect from nodata.
        if scope
            .all
            .iter()
            .any(|c| c.id == period_config.source && c.engine_type == "odim")
        {
            fail(format!(
                "period source '{}' is an ODIM composite, which serves undetect (no echo) as \
                 nodata: dry cells would be null instead of 0 mm, and means and coverage wrong; \
                 period products over ODIM composites are not supported yet",
                period_config.source
            ));
            continue;
        }
        let built_source = engines_by_id
            .get(&period_config.source)
            .or_else(|| scope.built.engines.get(&period_config.source));
        let source = match built_source.and_then(EngineHandle::period_source) {
            Some(source) => source,
            None => {
                fail(
                    match scope.all.iter().find(|c| c.id == period_config.source) {
                        None => format!(
                            "period source '{}' not found (it must be defined in the same config)",
                            period_config.source
                        ),
                        Some(c) if built_source.is_some() => format!(
                            "period source '{}' is a {} collection, not gridded observations \
                         (geotiff, satellite, zarr, netcdf or station-grid)",
                            c.id, c.engine_type
                        ),
                        Some(c) => format!("period source '{}' failed to load", c.id),
                    },
                );
                continue;
            }
        };
        let engine = match engine_reuse.take_period(&collection.id) {
            Some(live) => live,
            None => match engine_period::PeriodEngine::new(
                &collection.id,
                &period_config.source,
                source,
                period_config,
            ) {
                Ok(engine) => Arc::new(engine),
                Err(e) => {
                    fail(format!("failed to initialize period engine: {e}"));
                    continue;
                }
            },
        };
        engines_by_id.insert(collection.id.clone(), EngineHandle::Period(engine.clone()));
        period_engines.push(engine.clone());

        let parameters = ds_core::map_engine::MapEngine::raster_info(engine.as_ref()).parameters;
        let mut styles = || {
            collection_layer_styles(
                style_ctx,
                &mut styles_cache,
                collection,
                engine.as_ref(),
                &parameters,
                &bundle_index,
            )
        };
        if collection.apis.contains(&"edr".to_string()) {
            edr_engines.insert(
                collection.id.clone(),
                engine.clone() as Arc<dyn ds_core::edr_engine::EdrEngine>,
            );
            edr_collections.insert(collection.id.clone(), collection.clone());
            edr_styles.extend(styles());
            info!("Collection '{}': wired to EDR API", collection.id);
        }
        if collection.apis.contains(&"wms".to_string()) {
            map_engines.insert(
                collection.id.clone(),
                engine.clone() as Arc<dyn ds_core::map_engine::MapEngine>,
            );
            register_point_engine(
                &mut wms_point_engines,
                &collection.id,
                engine.clone() as Arc<dyn ds_core::edr_engine::EdrEngine>,
            );
            map_collections.insert(collection.id.clone(), collection.clone());
            map_styles.extend(styles());
            info!("Collection '{}': wired to WMS API", collection.id);
        }
        if collection.apis.contains(&"maps".to_string()) {
            maps_engines.insert(
                collection.id.clone(),
                engine.clone() as Arc<dyn ds_core::map_engine::MapEngine>,
            );
            maps_collections.insert(collection.id.clone(), collection.clone());
            maps_styles.extend(styles());
            info!("Collection '{}': wired to Maps API", collection.id);
        }
        if collection.apis.contains(&"tiles".to_string()) {
            tiles_engines.insert(
                collection.id.clone(),
                engine.clone() as Arc<dyn ds_core::map_engine::MapEngine>,
            );
            tiles_collections.insert(collection.id.clone(), collection.clone());
            tiles_styles.extend(styles());
            info!("Collection '{}': wired to Tiles API", collection.id);
        }

        // Nothing is served until a window is built from the source's
        // frames, which the poll reads: degraded until then.
        let has_data = engine.has_data();
        health.push(CollectionHealth {
            id: collection.id.clone(),
            engine_type: "period".into(),
            status: if has_data {
                CollectionStatus::Ready
            } else {
                CollectionStatus::Degraded
            },
            error: (!has_data).then(|| {
                engine
                    .waiting_for()
                    .unwrap_or_else(|| "waiting for the first poll".into())
            }),
        });
        info!(
            "Collection '{}': period products over '{}'",
            collection.id, period_config.source
        );
    }

    default_generic_root_layers(
        style_ctx,
        &bundle_index,
        [
            (&map_engines, &map_collections, &mut map_styles),
            (&maps_engines, &maps_collections, &mut maps_styles),
            (&tiles_engines, &tiles_collections, &mut tiles_styles),
        ],
        &mut edr_styles,
    );
    drop_foreign_root_styles([
        (&map_engines, &map_collections, &mut map_styles),
        (&maps_engines, &maps_collections, &mut maps_styles),
        (&tiles_engines, &tiles_collections, &mut tiles_styles),
    ]);
    default_root_contours(
        style_ctx,
        &bundle_index,
        [
            (&map_engines, &map_collections, &mut map_styles),
            (&maps_engines, &maps_collections, &mut maps_styles),
            (&tiles_engines, &tiles_collections, &mut tiles_styles),
        ],
    );

    // The render cache sizes are server-wide settings, passed in resolved:
    // the meta-tile pixel cache (#202, `[memory.caches] metatile` or
    // `[server] metatile_cache_mb`, `0` disables meta-tiling), the
    // rendered-image cache (#1028) and the vector-tile cache, which the
    // caller resolves once per accepted config
    // (`memory_caches::RenderCacheSizes`, #1313) and logs its warnings, so
    // a recovery pass neither re-derives nor re-logs them.
    let rendered_cache_mb = render_caches.rendered.mb;
    let metatile_cache_mb = render_caches.metatile.mb;
    let vector_tile_cache_mb = render_caches.vector_tile.mb;

    // Slot count fixed at boot by `init_render_concurrency` (`[server]
    // render_concurrency`, else 2× cores, min 8); the slots survive reloads.
    let render_concurrency = ds_executor::render_concurrency();
    let render_semaphore = ds_executor::RENDER_SLOTS.clone();
    // Reuse the live render caches across a reload and give them their new
    // size in place (#1311), keeping what fits: a reload preserves the warm
    // cache instead of dumping GBs of meta-tiles and forcing a cold re-warm
    // (see [`ReusableCaches`]). The resize is staged until the reload is
    // accepted. Startup, where `reuse` is empty, builds fresh, and so does a
    // size whose shards differ too much from a cache built at it, or a
    // disabled cache grown, which holds nothing to keep
    // (`resizes_in_place_to`). Stale entries survive harmlessly: a removed
    // collection's layer 404s before its cached tiles can be served (they
    // then age out via LRU), and a changed colormap re-colors as new
    // timesteps render (the cache key carries `time`); a hard guarantee for
    // an in-place colormap swap still needs a restart.
    // In `[memory] mode = "auto"` a cache no setting pins is the plan's to
    // size (#1312, `PlanSized`): reused as it is, no resize staged.
    let plan_sized_caches = reuse.plan_sized;
    let rendered_cache = match reuse.rendered {
        Some(c) if plan_sized_caches.rendered => c,
        Some(c) if c.resizes_in_place_to(rendered_cache_mb) => {
            let cache = c.clone();
            cache_resizes.push(Box::new(move || cache.resize(rendered_cache_mb)));
            c
        }
        live => {
            let live = live.map(|c| c.capacity());
            count_rebuilt(
                &mut cache_resizes,
                "rendered_cache",
                live,
                rendered_cache_mb,
            );
            Arc::new(ds_render::RenderedCache::new(rendered_cache_mb))
        }
    };
    let tile_cache = match reuse.tile {
        Some(c) if plan_sized_caches.tile => c,
        Some(c) if c.resizes_in_place_to(metatile_cache_mb) => {
            let cache = c.clone();
            cache_resizes.push(Box::new(move || cache.resize(metatile_cache_mb)));
            c
        }
        live => {
            let live = live.map(|c| c.capacity());
            count_rebuilt(
                &mut cache_resizes,
                "metatile_cache",
                live,
                metatile_cache_mb,
            );
            Arc::new(ds_render::MetaTileCache::new(metatile_cache_mb))
        }
    };
    // Vector-tile (MVT) cache is independent of the raster cache because the
    // workloads differ (1–50 KB vs 30–200 KB per tile). Sized by
    // `[memory.caches] vector_tile`, else a constant; reused across reloads
    // like the raster caches.
    let vector_tile_cache = match reuse.vector {
        Some(c) if plan_sized_caches.vector => c,
        Some(c) if c.resizes_in_place_to(vector_tile_cache_mb) => {
            let cache = c.clone();
            cache_resizes.push(Box::new(move || cache.resize(vector_tile_cache_mb)));
            c
        }
        live => {
            let live = live.map(|c| c.capacity_bytes());
            count_rebuilt(
                &mut cache_resizes,
                "vector_tile_cache",
                live,
                vector_tile_cache_mb,
            );
            Arc::new(ds_mvt::VectorTileCache::new(vector_tile_cache_mb))
        }
    };

    // Set initial render semaphore total gauge
    RENDER_SEMAPHORE_TOTAL.set(render_concurrency as i64);

    // Cross-API tileset links follow what the Tiles service actually
    // registered, not the `apis` list: a nowcast renders only map tiles and a
    // polar-volume network registers per-site ids (#789).
    let map_tileset_ids = tiles_engines.keys().cloned().collect();
    let vector_tileset_ids = tiles_feature_engines.keys().cloned().collect();
    // EDR `items` (#928) is the collection's own FeatureEngine, for every EDR
    // collection whose engine has one: listing `edr` enables the query,
    // whether or not the collection also lists `features`.
    let edr_feature_engines = edr_engines
        .keys()
        .filter_map(|id| {
            let engine = engines_by_id.get(id)?.edr_items_engine()?;
            Some((id.clone(), engine))
        })
        .collect();

    let served_by = served_by(&edr_engines, &map_engines, &volume_engines);

    LoadResult {
        served_by,
        edr_state: EdrState {
            engines: edr_engines,
            feature_engines: edr_feature_engines,
            collections: edr_collections,
            discovery: discovery.clone(),
            styles: edr_styles,
            base_url: base_url.to_string(),
            trust_proxy_headers,
        },
        features_state: FeaturesState {
            engines: feature_engines,
            collections: feature_collections,
            discovery: discovery.clone(),
            base_url: base_url.to_string(),
            trust_proxy_headers,
            vector_tileset_ids,
            collection_pages: feature_collection_pages,
        },
        wms_state: WmsState {
            engines: map_engines,
            point_engines: wms_point_engines,
            collections: map_collections,
            styles: map_styles,
            render_semaphore: render_semaphore.clone(),
            rendered_cache: rendered_cache.clone(),
            tile_cache,
            base_url: base_url.to_string(),
            trust_proxy_headers,
        },
        maps_state: MapsState {
            engines: maps_engines,
            collections: maps_collections,
            discovery: discovery.clone(),
            styles: maps_styles,
            render_semaphore: render_semaphore.clone(),
            rendered_cache: rendered_cache.clone(),
            base_url: base_url.to_string(),
            trust_proxy_headers,
            map_tileset_ids,
        },
        tiles_state: TilesState {
            map_engines: tiles_engines,
            collections: tiles_collections,
            discovery: discovery.clone(),
            styles: tiles_styles,
            feature_engines: tiles_feature_engines,
            feature_collections: tiles_feature_collections,
            render_semaphore: render_semaphore.clone(),
            rendered_cache: rendered_cache.clone(),
            vector_tile_cache: vector_tile_cache.clone(),
            base_url: base_url.to_string(),
            trust_proxy_headers,
        },
        tiles_3d_state: api_3dtiles::TilesState3d {
            volume_engines,
            collections: volume_collections,
            // Only for a quantity a poll brings in after these styles were
            // resolved (until the next reload, like its WMS layer).
            colormap: api_3dtiles::default_point_colormap(),
            quantity_styles: volume_quantity_styles,
            collection_pages: volume_collection_pages,
            // Its own process-lifetime pool, NOT `render_semaphore`: a cold
            // 3D preload must not occupy WMS/Maps/Tiles render slots (#380).
            content_semaphore: api_3dtiles::CONTENT_SLOTS.clone(),
            base_url: base_url.to_string(),
            trust_proxy_headers,
        },
        health,
        geotiff_engines,
        querydata_engines,
        grib_engines,
        zarr_engines,
        satellite_engines,
        netcdf_engines,
        netcdf_parameters,
        odim_engines,
        odim_volume_engines,
        pvol_sites,
        cap_engines,
        bufr_engines,
        postgis_engines,
        nowcast_engines,
        nowcast_dependency_updates,
        cache_resizes,
        station_grid_engines,
        period_engines,
        engines_by_id,
        wind_by_id,
    }
}

/// What EDR, WMS and 3D Tiles serve of each collection id this load
/// registered (#1228): EDR's query types, and whether WMS and 3D Tiles
/// serve the id. The shared root's collection page links each and builds
/// its example requests from them, so it offers no service or EDR query the
/// id does not reach. `apis` cannot say: it lists what a configured
/// collection is wired to, which the ids derived from it need not all be —
/// a radar volume's network inventory keeps the configured id for Features
/// alone, its sites get the rest — and an EDR engine offers its own query
/// types (a nowcast answers no position). Read once per load, never per
/// request (root CLAUDE.md rule 10).
pub(crate) fn served_by(
    edr: &HashMap<String, Arc<dyn ds_core::edr_engine::EdrEngine>>,
    wms: &HashMap<String, Arc<dyn ds_core::map_engine::MapEngine>>,
    volume: &HashMap<String, Arc<dyn ds_core::volume::VolumeEngine>>,
) -> api_common::shared::ServedByMap {
    edr.keys()
        .chain(wms.keys())
        .chain(volume.keys())
        .map(|id| {
            let served = api_common::shared::ServedBy {
                edr: edr.get(id).map(|engine| engine.supported_query_types()),
                wms: wms.contains_key(id),
                tiles_3d: volume.contains_key(id),
            };
            (id.clone(), Arc::new(served))
        })
        .collect()
}

/// The [`ServerState::served_by`] snapshot as the shared root reads it: a
/// lookup in the accepted load's map.
pub struct ServedBySnapshot(pub Arc<ArcSwap<api_common::shared::ServedByMap>>);

impl api_common::shared::CollectionServices for ServedBySnapshot {
    fn served_by(&self, id: &str) -> Option<Arc<api_common::shared::ServedBy>> {
        self.0.load().get(id).cloned()
    }
}

/// The shared OGC API root's Maps block (#789) over `maps`. Its legend
/// route answers a raster collection only Tiles draws (`tiles` but not
/// `maps` in its `apis`) from Tiles' registry, `tiles`, whose shared-root
/// styles link it (#792).
pub fn shared_maps_block(
    maps: api_maps::AppState,
    tiles: api_tiles::AppState,
) -> api_maps::MapsBlock {
    api_maps::MapsBlock::new(maps).with_style_fallback(api_maps::StyleFallback::over(
        tiles,
        |tiles| &tiles.map_engines,
        |tiles| &tiles.styles,
    ))
}

/// Register a WMS collection's EDR engine for GetFeatureInfo (#1064) when it
/// answers position queries (`api_wms::feature_info::answers_position`),
/// whether or not the collection lists `edr`: the WMS reads a layer's value
/// with it, and listing `edr` only decides whether EDR routes are published.
/// The capability is read here, once per load, never per request.
fn register_point_engine(
    point_engines: &mut HashMap<String, Arc<dyn ds_core::edr_engine::EdrEngine>>,
    id: &str,
    engine: Arc<dyn ds_core::edr_engine::EdrEngine>,
) {
    if api_wms::feature_info::answers_position(engine.as_ref()) {
        point_engines.insert(id.to_string(), engine);
    }
}

/// The `MapEngine` and `EdrEngine` a collection registers: its engine
/// wrapped in [`ds_core::derive::Derived`], which adds wind speed and
/// direction derived from u/v components (#897), geopotential height
/// derived from geopotential (#948), and relative humidity and dew point
/// derived from their ingredients (#898), or the engine itself when the
/// collection opts out of all three (`derive_wind = false`,
/// `derive_geopotential_height = false`, `derive_humidity = false`).
///
/// A reused engine (`reused_engine`) keeps its wrapper: the registered `Arc`
/// then survives an incremental reload like the engine does (a nowcast
/// checks its source's identity), and the per-candidate load log is not
/// repeated. A changed opt-out changes the collection's config, so its
/// engine and wrapper are rebuilt. A GRIB source registers one wrapper per
/// level family, all under its configured collection id (`source_id`) in
/// `built`.
fn derived_wrapped<E>(
    source_id: &str,
    collection: &CollectionConfig,
    engine: &Arc<E>,
    reused_engine: bool,
    reuse: &mut EngineReuse,
    built: &mut WindHandles,
) -> (
    Arc<dyn ds_core::map_engine::MapEngine>,
    Arc<dyn ds_core::edr_engine::EdrEngine>,
)
where
    E: ds_core::map_engine::MapEngine
        + ds_core::edr_engine::EdrEngine
        + ds_core::wind::WindSource
        + 'static,
{
    let derive = ds_core::derive::Derivations {
        wind: collection.derives_wind(),
        geopotential_height: collection.derives_geopotential_height(),
        humidity: collection.derives_humidity(),
    };
    if !derive.any() {
        return (engine.clone(), engine.clone());
    }
    let reused = reused_engine
        .then(|| {
            reuse
                .wind
                .get_mut(source_id)
                .and_then(|views| views.remove(&collection.id))
        })
        .flatten();
    let wind = reused.unwrap_or_else(|| {
        Arc::new(ds_core::derive::Derived::with(
            collection.id.clone(),
            engine.clone(),
            derive,
            derived_log(),
        ))
    });
    built
        .entry(source_id.to_string())
        .or_default()
        .insert(collection.id.clone(), wind.clone());
    (wind.clone(), wind)
}

/// The derived-parameter load log: one line per candidate, a u/v pair
/// (`Collection 'x': wind u/v: …`, #897), a geopotential
/// (`Collection 'x': geopotential height z: …`, #948) or a temperature's
/// level (`Collection 'x': humidity 2t: …`, #898), saying what was derived
/// from what, or what was not and why.
fn derived_log() -> ds_core::derive::DerivationLog {
    Arc::new(|collection: &str, outcome: &ds_core::derive::Outcome| {
        info!("Collection '{collection}': {outcome}");
    })
}

/// Legacy-behavior fallback when style resolution fails despite config
/// validation: a default-only style map on viridis 0..1.
fn fallback_default_styles(ctx: &ds_render::StyleContext) -> HashMap<String, ds_render::StyleInfo> {
    let r = ctx
        .build_colormap(&ds_render::StyleSpec::default())
        .expect("viridis is always registered");
    let mut styles = HashMap::new();
    styles.insert(
        "default".to_string(),
        ds_render::StyleInfo {
            name: "default".to_string(),
            title: "Default".to_string(),
            colormap: r.colormap,
            palette: r.palette,
            min: r.min,
            max: r.max,
            parameter: None,
            contour: None,
        },
    );
    styles
}

/// Whether a resolved style palette is the generic normalized fallback
/// (viridis, grayscale), for the #320 diagnostic. Resolution stretches a
/// normalized palette onto the style's range, so the resolved copy is no
/// longer flagged normalized (#823); ask the registry about its source.
fn is_generic_fallback(ctx: &ds_render::StyleContext, palette: &ds_render::Palette) -> bool {
    ctx.registry()
        .get(&palette.name)
        .is_some_and(|p| p.normalized)
}

/// The root map layer's style, WMS `LAYERS=<collection>` or a Maps or
/// Tiles request without `parameter-name`, when it draws the generic
/// normalized palette that nothing configured chose: the #320 warning's
/// condition. Resolved as those requests resolve it
/// ([`ds_render::resolve_layer_style`]), so a multi-parameter collection's
/// root layer is its default parameter's layer (#1161), which a built-in
/// parameter default may style. A configured palette is never warned, a
/// deliberate viridis included: a style bundle, the `[wms]` colormap or
/// stops, or the drawn parameter's own `[[wms.parameters]]` palette.
fn generic_root_layer<'a>(
    ctx: &ds_render::StyleContext,
    collection: &CollectionConfig,
    bundles: &HashMap<&str, &StyleBundle>,
    styles: &'a HashMap<String, HashMap<String, ds_render::StyleInfo>>,
    id: &str,
    info: &'a ds_core::map_engine::RasterInfo,
) -> Option<ds_render::LayerStyle<'a>> {
    if resolve_bundle(collection, bundles).is_some() {
        return None;
    }
    let root = ds_render::resolve_layer_style(styles, id, None, Some(info), "default").ok()?;
    let configured = collection.wms.as_ref().is_some_and(|w| {
        w.colormap.is_some()
            || !w.color_stops.is_empty()
            || root.parameter.is_some_and(|drawn| {
                w.parameters
                    .iter()
                    .any(|p| p.name == drawn && (p.colormap.is_some() || !p.color_stops.is_empty()))
            })
    });
    (!configured && is_generic_fallback(ctx, &root.style.palette)).then_some(root)
}

/// One map API's registries: its engines, collections and style layers.
type MapRegistry<'a> = (
    &'a HashMap<String, Arc<dyn ds_core::map_engine::MapEngine>>,
    &'a HashMap<String, CollectionConfig>,
    &'a mut HashMap<String, HashMap<String, ds_render::StyleInfo>>,
);

/// The #320 fallback, once per map collection of a load, for a root layer
/// that draws the generic palette ([`generic_root_layer`]). A root layer
/// on the collection's own style layer draws the engine's default
/// parameter, which only the engine names, so it takes that parameter's
/// built-in default ([`ds_render::StyleContext::base_layer_default`]) in
/// every map API, and in EDR's styles too, so EDR and the map APIs keep
/// one resolution (the `f=png` plot draws a parameter without a style
/// layer of its own with the collection's default, #1159): the events
/// shape's strike-age layer is one. A root layer still generic after that
/// is warned.
fn default_generic_root_layers(
    ctx: &ds_render::StyleContext,
    bundles: &HashMap<&str, &StyleBundle>,
    registries: [MapRegistry<'_>; 3],
    edr_styles: &mut HashMap<String, HashMap<String, ds_render::StyleInfo>>,
) {
    let mut decided: HashMap<String, Option<ds_render::StyleInfo>> = HashMap::new();
    for (engines, collections, styles) in registries {
        for (id, engine) in engines {
            let Some(collection) = collections.get(id) else {
                continue;
            };
            if !decided.contains_key(id) {
                let info = engine.raster_info_shared();
                let default = generic_root_layer(ctx, collection, bundles, styles, id, &info)
                    .and_then(|root| root_layer_default(ctx, collection, id, &info, root));
                decided.insert(id.clone(), default);
            }
            if let (Some(Some(default)), Some(layer)) = (decided.get(id), styles.get_mut(id)) {
                layer.insert("default".to_string(), default.clone());
            }
        }
    }
    for (id, default) in decided {
        if let (Some(default), Some(layer)) = (default, edr_styles.get_mut(&id)) {
            layer.insert("default".to_string(), default);
        }
    }
}

/// Take off the root layer of every map collection that draws one parameter
/// the named styles tagged with another one (`parameter = "..."`, #97). A
/// style bundle shared by several collections tags a style for the
/// collections that have its parameter; elsewhere it would paint this
/// collection's data with another quantity's colours. A multi-parameter
/// collection keeps its tagged styles on the root layer, where each draws
/// its own parameter ([`ds_render::resolve_layer_style`]).
fn drop_foreign_root_styles(registries: [MapRegistry<'_>; 3]) {
    let mut logged: HashSet<String> = HashSet::new();
    for (engines, collections, styles) in registries {
        for (id, engine) in engines {
            let (Some(collection), Some(layer)) = (collections.get(id), styles.get_mut(id)) else {
                continue;
            };
            let info = engine.raster_info_shared();
            // GRIB lists no parameters only while it has no data, and then
            // names a placeholder default: nothing says what it will draw.
            let unknown = info.parameter.is_empty()
                || (info.parameters.is_empty() && collection.engine_type == "grib");
            if unknown || info.parameters.len() > 1 {
                continue;
            }
            let drawn = |p: &str| {
                p == info.parameter || info.parameters.iter().any(|listed| listed.name == p)
            };
            let mut dropped: Vec<String> = Vec::new();
            layer.retain(|name, style| {
                let foreign = style.parameter.as_deref().is_some_and(|p| !drawn(p));
                if foreign {
                    dropped.push(name.clone());
                }
                !foreign
            });
            if !dropped.is_empty() && logged.insert(id.clone()) {
                dropped.sort_unstable();
                info!(
                    "Collection '{id}': style(s) {} not offered, their 'parameter' is not '{}', \
                     the one the collection draws",
                    dropped.join(", "),
                    info.parameter
                );
            }
        }
    }
}

/// The built-in contour style (#1378) on the root layer of every map
/// collection whose engine draws one parameter there, once per collection
/// of a load: such a collection is one WMS layer, its own, so the
/// `contours` style a parameter layer gets
/// ([`ds_render::StyleContext::parameter_layer_styles`]) belongs on it too
/// ([`ds_render::StyleContext::base_layer_contours`]). A multi-parameter
/// collection's root layer offers only the collection's styles.
fn default_root_contours(
    ctx: &ds_render::StyleContext,
    bundles: &HashMap<&str, &StyleBundle>,
    registries: [MapRegistry<'_>; 3],
) {
    let mut decided: HashMap<String, Option<ds_render::StyleInfo>> = HashMap::new();
    for (engines, collections, styles) in registries {
        for (id, engine) in engines {
            let Some(collection) = collections.get(id) else {
                continue;
            };
            let contours = decided.entry(id.clone()).or_insert_with(|| {
                let info = engine.raster_info_shared();
                // Station symbols are no field to trace (#1204).
                if info.parameters.len() > 1
                    || info.parameter.is_empty()
                    || is_station_symbol_collection(collection)
                {
                    return None;
                }
                let bundle = resolve_bundle(collection, bundles);
                ctx.base_layer_contours(collection, bundle, &info.parameter, Some(&info.unit))
                    .unwrap_or_else(|e| {
                        tracing::error!(
                            "Collection '{id}': built-in contour style for '{}' failed ({e})",
                            info.parameter
                        );
                        None
                    })
            });
            if let (Some(contours), Some(layer)) = (contours, styles.get_mut(id)) {
                layer
                    .entry(ds_render::CONTOUR_STYLE.to_string())
                    .or_insert_with(|| contours.clone());
            }
        }
    }
}

/// [`default_generic_root_layers`] for one collection whose root layer
/// draws the generic palette: the built-in default its own style layer
/// takes, else `None` after the #320 warning.
fn root_layer_default(
    ctx: &ds_render::StyleContext,
    collection: &CollectionConfig,
    id: &str,
    info: &ds_core::map_engine::RasterInfo,
    root: ds_render::LayerStyle<'_>,
) -> Option<ds_render::StyleInfo> {
    if root.layer == id {
        match ctx.base_layer_default(collection, None, &info.parameter, Some(&info.unit)) {
            Ok(Some(mut default)) => {
                if is_station_symbol_collection(collection) {
                    wrap_station_symbols(&mut default);
                }
                info!(
                    "Collection '{id}': no colormap configured — collection layer renders \
                     the built-in default for '{}', {} {}..{}",
                    info.parameter, default.palette.name, default.min, default.max
                );
                return Some(default);
            }
            Ok(None) => {}
            Err(e) => tracing::error!(
                "Collection '{id}': built-in default style for '{}' failed ({e})",
                info.parameter
            ),
        }
    }
    let style = root.style;
    match root.parameter.filter(|_| root.layer != id) {
        Some(parameter) => tracing::warn!(
            "Collection '{id}': no colormap configured and no built-in default for \
             its default parameter '{parameter}' — collection layer renders generic \
             {} {:.0}..{:.0}",
            style.palette.name,
            style.min,
            style.max
        ),
        None => tracing::warn!(
            "Collection '{id}': no colormap configured — collection layer renders \
             generic {} {:.0}..{:.0}{}",
            style.palette.name,
            style.min,
            style.max,
            if info.parameters.len() > 1 {
                " (parameter layers keep their own styles)"
            } else {
                ""
            }
        ),
    }
    None
}

/// Compute (once per collection) the full style-layer map: the collection
/// key plus one "{id}/{param}" key per parameter, resolved through the
/// shared StyleContext. Cached so the WMS, Maps and Tiles registries (and
/// EDR) share identical StyleInfo instances instead of re-resolving per
/// API (previously 3×). A layer whose engine paints marks at a reserved
/// value ([`ds_core::map_engine::MapEngine::layer_overlay`], the ODIM CELLS
/// track trails) gets every style wrapped to draw them (#410).
fn collection_layer_styles(
    ctx: &ds_render::StyleContext,
    cache: &mut HashMap<String, HashMap<String, HashMap<String, ds_render::StyleInfo>>>,
    collection: &CollectionConfig,
    engine: &dyn ds_core::map_engine::MapEngine,
    param_names: &[ds_core::map_engine::ParameterInfo],
    bundles: &HashMap<&str, &StyleBundle>,
) -> HashMap<String, HashMap<String, ds_render::StyleInfo>> {
    if let Some(hit) = cache.get(&collection.id) {
        return hit.clone();
    }
    let bundle = resolve_bundle(collection, bundles);
    let wrap = |parameter: &str, colormap: Arc<dyn ds_render::ColorMap>| match engine
        .layer_overlay(parameter)
    {
        Some(overlay) => Arc::new(ds_render::OverlayColorMap::new(
            colormap,
            overlay.sentinel,
            overlay.color,
        )) as Arc<dyn ds_render::ColorMap>,
        None => colormap,
    };
    let mut layers = HashMap::new();
    match ctx.collection_styles(collection, bundle) {
        Ok(styles) => {
            layers.insert(collection.id.clone(), styles);
        }
        Err(e) => {
            // Unknown colormap names are rejected at config validation
            // (validate_style_colormaps); reaching this is a bug. Keep the
            // legacy viridis fallback so the collection still renders.
            tracing::error!(
                "Collection '{}': style resolution failed ({e}); using viridis fallback",
                collection.id
            );
            layers.insert(collection.id.clone(), fallback_default_styles(ctx));
        }
    }
    if !param_names.is_empty() {
        match ctx.parameter_layer_styles(collection, bundle, param_names, &wrap) {
            Ok(maps) => layers.extend(maps),
            Err(e) => tracing::error!(
                "Collection '{}': parameter style resolution failed ({e})",
                collection.id
            ),
        }
    }
    if is_station_symbol_collection(collection) {
        // Station symbol layers (#1063, #1204): every style of the
        // collection, so no path draws the transparent ground in an opaque
        // nodata colour or a nodata marker as a value. Their pixels are
        // symbols, not a field, so they get no built-in contour lines
        // (#1378); a contour style the collection names stays.
        for styles in layers.values_mut() {
            styles.values_mut().for_each(wrap_station_symbols);
            if !names_style(collection, bundle, ds_render::CONTOUR_STYLE) {
                styles.remove(ds_render::CONTOUR_STYLE);
            }
        }
    }
    cache.insert(collection.id.clone(), layers.clone());
    layers
}

/// Whether `collection` configures a style called `name`, inline or through
/// its bundle.
fn names_style(collection: &CollectionConfig, bundle: Option<&StyleBundle>, name: &str) -> bool {
    let inline = collection
        .wms
        .iter()
        .flat_map(|w| &w.styles)
        .filter_map(|s| s.effective_name());
    let bundled = bundle
        .into_iter()
        .flat_map(|b| &b.extras)
        .filter_map(|e| e.effective_name());
    inline.chain(bundled).any(|n| n == name)
}

/// A station symbol layer's colormap (#1063, #1204): the transparent ground
/// and the nodata marker drawn as symbols, never as values.
fn wrap_station_symbols(style: &mut ds_render::StyleInfo) {
    style.colormap = Arc::new(ds_render::SymbolColorMap::new(
        style.colormap.clone(),
        ds_render::station_symbols::NODATA_MARKER,
    ));
}

/// Which map surfaces a station collection (CSV, BUFR, PostGIS) is wired
/// to.
#[derive(Debug, PartialEq, Eq)]
struct StationMapWiring {
    /// The raster map APIs it is registered with, of `wms`, `maps`, `tiles`.
    raster_apis: Vec<&'static str>,
    /// Its station symbol layers (#1063, #1204): styles resolved, midpoints
    /// handed to the engine, and for PostGIS the per-refresh frame
    /// fingerprint on.
    station_layers: bool,
    /// The station inventory as vector tiles (MVT): PostGIS station shapes.
    vector_tiles: bool,
}

/// The map wiring of a station collection; nothing for any other engine.
///
/// - PostGIS: the events shape's strike layer (#504) serves every raster
///   API listed. A station shape's symbol layers (#1063) are opt-in: a
///   `[postgis.map]` section, or `wms`/`maps` in `apis`. A station
///   collection listing only `tiles` without the section keeps its vector
///   tiles alone, as before the layers existed: no raster tileset, no
///   fingerprint statement per refresh, no style resolution and so no
///   generic-colormap warning.
/// - CSV and BUFR (#1204): the same opt-in, a `[csv.map]`/`[bufr.map]`
///   section or `wms`/`maps` in `apis`, and `tiles` alone opts in too: these
///   engines have no vector tiles, so a listed `tiles` would otherwise serve
///   nothing.
fn station_map_wiring(collection: &CollectionConfig) -> StationMapWiring {
    let lists = |api: &str| collection.apis.iter().any(|a| a == api);
    let postgis = collection.engine_type == "postgis";
    let map_section = match collection.engine_type.as_str() {
        "postgis" => collection.postgis.as_ref().is_some_and(|p| p.map.is_some()),
        "csv" => collection.csv.as_ref().is_some_and(|c| c.map.is_some()),
        "bufr" => collection.bufr.as_ref().is_some_and(|b| b.map.is_some()),
        _ => {
            return StationMapWiring {
                raster_apis: Vec::new(),
                station_layers: false,
                vector_tiles: false,
            }
        }
    };
    let events = postgis
        && collection
            .postgis
            .as_ref()
            .is_some_and(|p| p.observations.shape == "events");
    // `tiles` alone keeps a PostGIS station collection's vector tiles; CSV
    // and BUFR have none, so for them it opts in like `wms` and `maps`.
    let station_layers =
        !events && (map_section || lists("wms") || lists("maps") || (!postgis && lists("tiles")));
    StationMapWiring {
        raster_apis: ["wms", "maps", "tiles"]
            .into_iter()
            .filter(|api| lists(api) && (events || station_layers))
            .collect(),
        station_layers,
        vector_tiles: postgis && !events && lists("tiles"),
    }
}

/// A station collection whose map layers draw station symbols (#1063,
/// #1204), not a raster: CSV, BUFR and the PostGIS station shapes.
fn is_station_symbol_collection(collection: &CollectionConfig) -> bool {
    match collection.engine_type.as_str() {
        "csv" | "bufr" => true,
        "postgis" => collection
            .postgis
            .as_ref()
            .is_some_and(|p| p.observations.shape != "events"),
        _ => false,
    }
}

/// The station layers' overlap order (#1063, #1204): each parameter layer's
/// midpoint, the middle of its default style's value range. That range is
/// the style's `min`/`max`, which fall back to the palette's first and last
/// stops, so markers draw in ascending distance from it and the most
/// extreme value lands on top.
fn station_symbols(
    layers: &HashMap<String, HashMap<String, ds_render::StyleInfo>>,
    collection_id: &str,
    params: &[ds_core::map_engine::ParameterInfo],
) -> ds_render::station_symbols::StationSymbols {
    let midpoints = params
        .iter()
        .filter_map(|p| {
            let style = layers
                .get(&format!("{collection_id}/{}", p.name))?
                .get("default")?;
            Some((p.name.clone(), (style.min + style.max) / 2.0))
        })
        .collect();
    ds_render::station_symbols::StationSymbols::new(midpoints)
}

/// Resolve a collection's bound bundle; None if unset (validation rejects unresolved refs).
fn resolve_bundle<'a>(
    collection: &CollectionConfig,
    bundles: &'a HashMap<&str, &'a StyleBundle>,
) -> Option<&'a StyleBundle> {
    let bundle_ref = collection.wms.as_ref()?.style_bundle.as_deref()?;
    match bundles.get(bundle_ref).copied() {
        Some(b) => Some(b),
        None => {
            // validate() rejects unresolved refs, so this is defensive: log
            // so the inline-fallback path is observable if a caller somehow
            // bypasses validation.
            tracing::warn!(
                "Collection '{}': style_bundle '{}' not found in index — falling back to inline config",
                collection.id,
                bundle_ref
            );
            None
        }
    }
}

/// Reject unknown `colormap = "..."` names at config load. A typo'd name
/// previously fell back to viridis silently — the config "worked" but
/// rendered wrong. Runs against the same palette registry the styles are
/// built from (built-ins today; [[colormaps]] entries join in a later
/// phase).
pub fn validate_style_colormaps(
    collections: &[CollectionConfig],
    style_bundles: &[StyleBundle],
    parameter_defaults: &[ds_core::config::ParameterDefault],
    registry: &ds_render::PaletteRegistry,
) -> Result<(), ds_core::error::DataServerError> {
    let check = |owner: &str, name: Option<&str>| -> Result<(), ds_core::error::DataServerError> {
        if let Some(n) = name {
            if !registry.contains(n) {
                return Err(ds_core::error::DataServerError::Config(format!(
                    "{owner}: unknown colormap '{n}' (available: {})",
                    registry.names().join(", ")
                )));
            }
        }
        Ok(())
    };
    for (i, rule) in parameter_defaults.iter().enumerate() {
        check(
            &format!("[[parameter_defaults]] entry {}", i + 1),
            Some(rule.colormap.as_str()),
        )?;
    }
    for b in style_bundles {
        check(
            &format!("style_bundle '{}'", b.id),
            b.default.colormap.as_deref(),
        )?;
        for p in &b.parameters {
            check(
                &format!("style_bundle '{}' parameter '{}'", b.id, p.name),
                p.colormap.as_deref(),
            )?;
        }
        for e in &b.extras {
            check(
                &format!(
                    "style_bundle '{}' extra '{}'",
                    b.id,
                    e.effective_name().unwrap_or("<unnamed>")
                ),
                e.colormap.as_deref(),
            )?;
        }
    }
    for c in collections {
        if let Some(w) = &c.wms {
            let owner = format!("collection '{}'", c.id);
            check(&owner, w.colormap.as_deref())?;
            for s in &w.styles {
                check(
                    &format!(
                        "{owner} style '{}'",
                        s.effective_name().unwrap_or("<unnamed>")
                    ),
                    s.colormap.as_deref(),
                )?;
            }
            for p in &w.parameters {
                check(
                    &format!("{owner} parameter '{}'", p.name),
                    p.colormap.as_deref(),
                )?;
            }
        }
    }
    Ok(())
}

/// Per-status collection counts — what the `collections_*` gauges report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HealthCounts {
    pub total: i64,
    pub healthy: i64,
    pub degraded: i64,
    pub failed: i64,
    pub loading: i64,
}

impl HealthCounts {
    pub fn of(health: &[CollectionHealth]) -> Self {
        let count = |status| health.iter().filter(|h| h.status == status).count() as i64;
        HealthCounts {
            total: health.len() as i64,
            healthy: count(CollectionStatus::Ready),
            degraded: count(CollectionStatus::Degraded),
            failed: count(CollectionStatus::Failed),
            loading: count(CollectionStatus::Loading),
        }
    }
}

/// Update the health gauges from a health vector, returning what was set.
pub fn update_health_gauges(health: &[CollectionHealth]) -> HealthCounts {
    let counts = HealthCounts::of(health);
    COLLECTIONS_TOTAL.set(counts.total);
    COLLECTIONS_HEALTHY.set(counts.healthy);
    COLLECTIONS_DEGRADED.set(counts.degraded);
    COLLECTIONS_FAILED.set(counts.failed);
    COLLECTIONS_LOADING.set(counts.loading);
    counts
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

/// The admin token the server runs with: `ADMIN_TOKEN` (`env`) when it
/// holds one, else `[server] admin_token` (`config`), trimmed as the MCP
/// token is: a value read from a file often ends in a newline. A setting
/// that is empty or only whitespace counts as unset, with a WARN naming
/// it, so it never enables the admin endpoints with an empty token.
pub(crate) fn resolve_admin_token(env: Option<&str>, config: Option<&str>) -> Option<String> {
    let usable = |value: Option<&str>, setting: &str| {
        let value = value?.trim();
        if value.is_empty() {
            tracing::warn!(
                "{setting} is set but empty: ignored, as if unset. Set a non-empty token \
                 to enable the admin endpoints"
            );
            return None;
        }
        Some(value.to_string())
    };
    usable(env, "ADMIN_TOKEN").or_else(|| usable(config, "[server] admin_token"))
}

/// The budget of [`ServerState::admin_failures`], full.
pub(crate) fn admin_failure_budget() -> api_mcp::auth::RateLimiter {
    api_mcp::auth::RateLimiter::new(api_mcp::auth::FAILED_AUTH_PER_MIN)
}

/// Why [`require_admin_token`] refused a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AdminRefusal {
    /// 403: no admin token is configured.
    Disabled,
    /// 401: the token is missing or wrong.
    Unauthorized,
    /// 429: likewise, with the budget of failed attempts spent.
    RateLimited { retry_after_secs: u64 },
}

impl IntoResponse for AdminRefusal {
    fn into_response(self) -> axum::response::Response {
        let (status, error) = match self {
            Self::Disabled => (
                StatusCode::FORBIDDEN,
                "Admin endpoint is disabled. Set ADMIN_TOKEN env var or admin_token in [server] config to enable.",
            ),
            Self::Unauthorized => (
                StatusCode::UNAUTHORIZED,
                "Invalid or missing Bearer token",
            ),
            Self::RateLimited { .. } => (
                StatusCode::TOO_MANY_REQUESTS,
                "Too many failed attempts; retry later",
            ),
        };
        let mut response = (status, Json(json!({ "error": error }))).into_response();
        if let Self::RateLimited { retry_after_secs } = self {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, retry_after_secs.into());
        }
        response
    }
}

/// The `ADMIN_TOKEN` guard of every `/admin` endpoint: 403 while no token
/// is set, 401 unless the request carries it as a Bearer token. An empty
/// or whitespace-only token counts as no token, whatever built the state.
/// Tokens are compared in constant time, as the MCP guard compares its own.
///
/// Past [`api_mcp::auth::FAILED_AUTH_PER_MIN`] failures in a minute the
/// next ones are 429 (#1609). The budget is read only after a failed
/// comparison: the right token is accepted however many others fail.
pub(crate) fn require_admin_token(
    state: &ServerState,
    headers: &HeaderMap,
) -> Result<(), AdminRefusal> {
    let expected = state
        .admin_token
        .as_deref()
        .map(str::trim)
        .filter(|token| !token.is_empty());
    match expected {
        None => Err(AdminRefusal::Disabled),
        Some(expected_token) => {
            let provided = headers
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.strip_prefix("Bearer "))
                .map(str::trim);
            match provided {
                Some(token) if api_mcp::auth::token_matches(expected_token, token) => Ok(()),
                _ => {
                    let (outcome, refusal) = match state.admin_failures.admit() {
                        Ok(()) => ("unauthorized", AdminRefusal::Unauthorized),
                        Err(retry_after_secs) => (
                            "rate_limited",
                            AdminRefusal::RateLimited { retry_after_secs },
                        ),
                    };
                    ADMIN_AUTH_FAILURES.with_label_values(&[outcome]).inc();
                    Err(refusal)
                }
            }
        }
    }
}

/// POST /admin/collections/reload — re-read config and swap engines atomically.
pub async fn reload_handler(
    State(state): State<AdminState>,
    headers: HeaderMap,
) -> axum::response::Response {
    if let Err(refusal) = require_admin_token(&state, &headers) {
        return refusal.into_response();
    }
    serve_reload(&state, do_reload).await.into_response()
}

/// How long a reload request waits for `reload_lock` before answering 409.
const RELOAD_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// Run `reload` ([`do_reload`], outside tests) for one request and answer it.
pub(crate) async fn serve_reload(
    state: &AdminState,
    reload: impl FnOnce(&AdminState) -> Result<ReloadOutcome, ReloadError> + Send + 'static,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    // The startup load holds the lock until every collection is built
    // (#317), which can take minutes: say so at once.
    if state.startup.is_loading() {
        return Err((
            StatusCode::CONFLICT,
            Json(json!({
                "error": "The startup load is still running: collections are loading, or \
                          the steps after them have not finished. Retry shortly."
            })),
        ));
    }
    // Serialize reload requests — prevent concurrent reloads from racing.
    // A short wait first: the memory governor's step and a recovery pass
    // hold the lock briefly too, and a request that meets one should not
    // hear that a reload is running (#1315).
    let reload_guard =
        tokio::time::timeout(RELOAD_LOCK_WAIT, state.reload_lock.clone().lock_owned())
            .await
            .map_err(|_| {
                (
                    StatusCode::CONFLICT,
                    Json(json!({ "error": "A reload is already in progress" })),
                )
            })?;

    // Run the (blocking) reload on the background runtime so it never parks a
    // request-serving worker — same as the collections_dir watcher. Use
    // `spawn` (an async task on a poll-runtime worker), NOT `spawn_blocking`:
    // engine construction calls `ds-storage` through the ambient runtime
    // handle, and Critical Rule 7 keeps that to runtime workers; a
    // `spawn_blocking` worker must use the explicit-runtime APIs (`get_on`).
    // The `block_in_place` inside is valid on a multi-thread worker; it panics
    // only in current-thread execution or a `LocalSet`.
    let state2 = state.clone();
    let outcome = crate::poll_runtime()
        .spawn(async move {
            // The task owns the guard, not this future: hyper drops this
            // future when the client disconnects, and the reload runs on
            // (#1402). A panic releases it too: a Tokio mutex does not poison.
            let _reload_guard = reload_guard;
            reload(&state2)
        })
        .await;
    match outcome {
        Ok(Ok(o)) => Ok(Json(json!({
            "status": "ok",
            "ready": o.ready,
            "degraded": o.degraded,
            "configured": o.configured,
            "collections": o.health,
        }))),
        Ok(Err(ReloadError::ConfigRead(e))) => Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("Failed to read config: {e}") })),
        )),
        Ok(Err(ReloadError::NoReadyCollections { configured })) => Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({
                "error": "Reload produced 0 working collections, keeping old state",
                "configured": configured
            })),
        )),
        Err(e) => {
            tracing::error!("Reload task failed to join: {e}");
            Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "Reload task failed" })),
            ))
        }
    }
}

/// Outcome of a successful reload — counts + final health for the response/log.
pub(crate) struct ReloadOutcome {
    pub ready: usize,
    pub degraded: usize,
    pub configured: usize,
    pub health: Vec<CollectionHealth>,
}

/// Why a reload was rejected — the live registry is left untouched in both cases.
#[derive(Debug)]
pub(crate) enum ReloadError {
    /// Re-reading / parsing the config failed (e.g. a malformed collection file).
    ConfigRead(String),
    /// The new config produced zero `Ready` collections; the old state is kept.
    NoReadyCollections { configured: usize },
}

/// Split old/new engine lists by `Arc` identity: engines only in `old` were
/// removed or rebuilt by this reload (candidates for `shutdown()`), engines
/// only in `new` were freshly built (need their poll loop spawned). Engines
/// in BOTH lists were reused verbatim and must get neither (#574).
fn diff_by_identity<T>(old: &[Arc<T>], new: &[Arc<T>]) -> (Vec<Arc<T>>, Vec<Arc<T>>) {
    let removed = old
        .iter()
        .filter(|o| !new.iter().any(|n| Arc::ptr_eq(n, o)))
        .cloned()
        .collect();
    let added = new
        .iter()
        .filter(|n| !old.iter().any(|o| Arc::ptr_eq(o, n)))
        .cloned()
        .collect();
    (removed, added)
}

/// Re-read the config from `state.config_path`, rebuild only the collections
/// whose config changed (#574 — unchanged ones reuse their live engines), and
/// atomically swap the registries — the shared core behind both
/// `POST /admin/collections/reload` and the `collections_dir` watcher.
///
/// The caller serializes reloads by holding `state.reload_lock` for the whole
/// call (the HTTP handler `try_lock`s → 409 on contention and moves its guard
/// into the task calling this; the watcher `lock().await`s). A guard in a
/// future that can be dropped while this runs serializes nothing (#1402).
///
/// On `Err` the live state is untouched: old engines and their poll loops keep
/// running, and the freshly-built (rejected) engines are dropped with their
/// loops never spawned. The (blocking) load runs synchronously — call it off
/// the request-serving runtime (the watcher uses `poll_runtime()`).
pub(crate) fn do_reload(state: &AdminState) -> Result<ReloadOutcome, ReloadError> {
    info!(
        "Reloading collections, re-reading config from {}",
        state.config_path
    );

    let (config, config_warnings) = ds_core::config::ServerConfig::from_file(&state.config_path)
        .map_err(|e| {
            tracing::error!("Reload failed: {e}");
            ReloadError::ConfigRead(format!("{e}"))
        })?;
    for warning in &config_warnings {
        tracing::warn!("{warning}");
    }
    if let Some(warning) = render_concurrency_reload_warning(config.server.render_concurrency) {
        tracing::warn!("{warning}");
    }
    if let Some(warning) = BOOT_OPS_LISTEN.get().and_then(|live| {
        ops_listen_reload_warning(live.as_deref(), config.server.ops_listen.as_deref())
    }) {
        tracing::warn!("{warning}");
    }
    if let Some(warning) = state_dir_reload_warning(
        state_dir(),
        config
            .server
            .state_dir_path(std::path::Path::new(&state.config_path))
            .as_deref(),
    ) {
        tracing::warn!("{warning}");
    }
    // `[memory.caches]` (#1313): an unknown key rejects the reload. A
    // reload re-reads it, `[server] rendered_cache_mb` and the deprecated
    // `[wms]` fallback like `metatile_cache_mb` (#1028): `AcceptedLoad::new`
    // takes the sizes, their warnings are logged once here.
    let cache_settings = crate::memory_caches::CacheSettings::of(&config).map_err(|e| {
        tracing::error!("Reload failed: {e}");
        ReloadError::ConfigRead(e)
    })?;
    crate::memory_caches::log_warnings(&config, &cache_settings);
    // Keys a style entry does not know load, but are reported (#1378).
    for warning in config.style_key_warnings() {
        tracing::warn!("{warning}");
    }
    // As are remote sources read over plain http (#1613).
    for warning in config.plain_http_warnings() {
        tracing::warn!("{warning}");
    }

    // Rebuild the palette registry (built-ins + [[colormaps]] +
    // colormaps_dir) and run the same colormap-name validation as startup:
    // an unknown name or a broken palette file rejects the reload and keeps
    // the old registry serving.
    let config_dir = std::path::Path::new(&state.config_path)
        .parent()
        .map(std::path::Path::to_path_buf);
    let palette_registry = crate::colormaps::build_palette_registry(&config, config_dir.as_deref())
        .map_err(|e| {
            tracing::error!("Reload failed: {e}");
            ReloadError::ConfigRead(format!("{e}"))
        })?;
    validate_style_colormaps(
        &config.collections,
        &config.style_bundles,
        &config.parameter_defaults,
        &palette_registry,
    )
    .map_err(|e| {
        tracing::error!("Reload failed: {e}");
        ReloadError::ConfigRead(format!("{e}"))
    })?;
    let style_ctx = ds_render::StyleContext::new(palette_registry).with_defaults(
        ds_render::defaults::ParameterDefaults::with_overrides(
            crate::colormaps::config_default_overrides(&config.parameter_defaults),
        ),
    );

    let fingerprint = crate::colormaps::style_config_fingerprint(&config, config_dir.as_deref());
    apply_load(
        state,
        Arc::new(AcceptedLoad::new(
            &config,
            style_ctx,
            fingerprint,
            state.learned_records.clone(),
        )),
        false,
    )
}

/// Inputs already accepted through startup or an explicit reload. Recovery must
/// never pick up unapproved file edits or discard command-line collection filters.
pub struct AcceptedLoad {
    collections: Vec<CollectionConfig>,
    style_bundles: Vec<ds_core::config::StyleBundle>,
    styles: ds_render::StyleContext,
    base_url: String,
    trust_proxy_headers: ds_core::proxy::TrustedProxyHeaders,
    /// `[server] log_client_network` (#995).
    log_client_network: bool,
    /// `[discovery]`: outside the collections' configs, so a change to it
    /// alone redescribes every collection and rebuilds no engine (#1356).
    discovery: ds_core::discovery::Discovery,
    /// The render output caches' sizes and where they came from: their
    /// `[memory.caches]` keys, `[server]` aliases or the deprecated `[wms]`
    /// fallback (#1028, #1313).
    render_cache_sizes: crate::memory_caches::RenderCacheSizes,
    /// `[memory.caches]` (#1313), applied after the load is accepted.
    cache_settings: crate::memory_caches::CacheSettings,
    /// `[memory] total_mb`, the memory plan's total when set (#1312).
    memory_total_mb: Option<u64>,
    /// `[memory] mode`: whether the plan resizes anything (#1312).
    memory_mode: ds_core::config::MemoryMode,
    /// `[memory] elastic`: what elastic memory does (#1314).
    memory_elastic: ds_core::config::ElasticMode,
    mcp_enabled: bool,
    fingerprint: u64,
}

impl AcceptedLoad {
    /// `learned` is the server's one record registry
    /// ([`ServerState::learned_records`]).
    pub fn new(
        config: &ds_core::config::ServerConfig,
        styles: ds_render::StyleContext,
        fingerprint: u64,
        learned: Arc<ds_core::discovery::LearnedRecords>,
    ) -> Self {
        let cache_settings = crate::memory_caches::CacheSettings::known(config);
        Self {
            collections: config.collections.clone(),
            style_bundles: config.style_bundles.clone(),
            styles,
            base_url: config.server.base_url(),
            trust_proxy_headers: config.server.trust_proxy_headers,
            log_client_network: config.server.log_client_network,
            discovery: config.discovery(learned),
            render_cache_sizes: crate::memory_caches::RenderCacheSizes::of(config, &cache_settings),
            cache_settings,
            memory_total_mb: config.memory.as_ref().and_then(|m| m.total_mb),
            memory_mode: config.memory.as_ref().map(|m| m.mode).unwrap_or_default(),
            memory_elastic: config
                .memory
                .as_ref()
                .map(|m| m.elastic)
                .unwrap_or_default(),
            mcp_enabled: config.mcp.as_ref().is_some_and(|m| m.enabled),
            fingerprint,
        }
    }

    pub(crate) fn render_cache_sizes(&self) -> &crate::memory_caches::RenderCacheSizes {
        &self.render_cache_sizes
    }

    /// The accepted collections, in the config's order.
    pub(crate) fn collections(&self) -> &[CollectionConfig] {
        &self.collections
    }

    pub(crate) fn cache_settings(&self) -> &crate::memory_caches::CacheSettings {
        &self.cache_settings
    }

    pub(crate) fn memory_total_mb(&self) -> Option<u64> {
        self.memory_total_mb
    }

    pub(crate) fn memory_mode(&self) -> ds_core::config::MemoryMode {
        self.memory_mode
    }

    /// What elastic memory does (#1314): `[memory] elastic` in `mode =
    /// "auto"`, else off, since nothing moves outside it.
    pub(crate) fn memory_elastic(&self) -> ds_core::config::ElasticMode {
        self.memory_elastic.under(self.memory_mode)
    }

    /// Whether the memory plan applies its sizes: `[memory] mode = "auto"`
    /// with a total ([`crate::memory_plan::plans_sizes`]). The one gate of
    /// every reload path that leaves a size to the plan (`PlanSized`,
    /// `EngineReuse::plan_sized`, `[memory.caches]`), and of the plan's own
    /// apply, so none leaves a size to a plan that does not apply.
    pub(crate) fn plans_sizes(&self) -> bool {
        crate::memory_plan::plans_sizes(self.memory_mode, self.memory_total_mb)
    }
}

fn remote_radar(c: &CollectionConfig) -> bool {
    matches!(c.engine_type.as_str(), "odim" | "odim-volume")
        && c.odim.as_ref().is_some_and(|o| {
            (o.endpoint.is_some() && o.bucket.is_some())
                || (c.engine_type == "odim"
                    && c.data_path
                        .as_ref()
                        .is_some_and(|p| p.starts_with("https://") || p.starts_with("http://")))
        })
}

/// Whether a remote radar source is still to load: its own entry, under its
/// configured id, is not `Ready`. A PVOL site's entry (`{base}-{nod}`) is no
/// configured id, so a site whose volumes left the catalog, `Degraded` in
/// `/health` ([`RADAR_SITE_ABSENT`]), starts no recovery pass (#1511).
pub(crate) fn has_pending_radar(
    collections: &[CollectionConfig],
    health: &[CollectionHealth],
) -> bool {
    collections.iter().any(|c| {
        remote_radar(c)
            && health
                .iter()
                .any(|h| h.id == c.id && h.status != CollectionStatus::Ready)
    })
}

/// Only an all-remote-radar deployment may boot with every collection failed.
/// A pending remote radar must not conceal a failed local/configured collection.
pub(crate) fn can_start_failed_radar(collections: &[CollectionConfig]) -> bool {
    !collections.is_empty() && collections.iter().all(remote_radar)
}

#[cfg(test)]
mod radar_startup_policy_tests {
    use super::*;

    #[test]
    fn mixed_local_failures_do_not_gain_the_remote_startup_exception() {
        let remote: CollectionConfig = toml::from_str(
            r#"
id = "radar"
title = "radar"
description = "test"
engine_type = "odim"
[odim]
endpoint = "https://example.com"
bucket = "radar"
"#,
        )
        .unwrap();
        let local: CollectionConfig = toml::from_str(
            r#"
id = "local"
title = "local"
description = "test"
data_path = "/missing/weather.csv"
"#,
        )
        .unwrap();
        assert!(can_start_failed_radar(std::slice::from_ref(&remote)));
        assert!(!can_start_failed_radar(&[remote.clone(), local]));
        let mut local_radar = remote.clone();
        local_radar.odim.as_mut().unwrap().endpoint = None;
        local_radar.odim.as_mut().unwrap().bucket = None;
        local_radar.data_path = Some("/missing/radar".into());
        assert!(!can_start_failed_radar(&[remote, local_radar]));
        assert!(!can_start_failed_radar(&[]));
    }
}

/// Retry failed startup scans and register newly discovered PVOL sites (local
/// or remote, #1462) / GRIB level families / NetCDF layers. The loader wires
/// routes and dependent nowcasts as well.
/// Run only on the background runtime, serialized with manual/watcher reloads.
pub(crate) async fn radar_recovery_loop(state: AdminState) {
    let mut delay = std::time::Duration::from_secs(30);
    while state.recovery_shutdown.sleep(delay).await {
        // A pass registers the whole accepted config again: while the
        // startup load runs it would build its unpublished collections a
        // second time (#317).
        if state.startup.is_loading() {
            continue;
        }
        let Ok(_guard) = state.reload_lock.try_lock() else {
            continue;
        };
        if state.recovery_shutdown.is_shutdown() {
            break;
        }
        match recover_radar_once(&state) {
            Ok(RecoveryOutcome::Idle | RecoveryOutcome::Recovered) => {
                delay = std::time::Duration::from_secs(30);
            }
            Ok(RecoveryOutcome::Pending) => {
                delay = (delay * 2).min(std::time::Duration::from_secs(300));
            }
            Err(error) => {
                tracing::warn!(
                    "Source registration/recovery failed; preserving live collections: {error:?}"
                );
                delay = (delay * 2).min(std::time::Duration::from_secs(300));
            }
        }
    }
}

#[derive(Debug, PartialEq)]
pub(crate) enum RecoveryOutcome {
    Idle,
    Pending,
    Recovered,
}

pub(crate) fn recover_radar_once(state: &AdminState) -> Result<RecoveryOutcome, ReloadError> {
    let Some(inputs) = state
        .accepted_load
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
    else {
        return Ok(RecoveryOutcome::Idle);
    };
    if !has_pending_radar(
        &inputs.collections,
        &state.health.read().unwrap_or_else(|e| e.into_inner()),
    ) && !grib_registration_changed(state, &inputs.collections)
        && !netcdf_registration_changed(state)
        && !pvol_registration_changed(state)
    {
        return Ok(RecoveryOutcome::Idle);
    }
    let outcome = apply_load(state, inputs, true)?;
    // A partial reload can be accepted while a source is still down. Keep the
    // backoff in that case too, instead of hammering it every base interval.
    // A radar site whose volumes are away is no source down: a poll brings
    // it back, and backing off would only delay the next site's pass.
    if outcome.health.iter().any(|h| {
        h.status != CollectionStatus::Ready
            && matches!(h.engine_type.as_str(), "odim" | "odim-volume")
            && !is_absent_radar_site(h)
    }) {
        return Ok(RecoveryOutcome::Pending);
    }
    Ok(RecoveryOutcome::Recovered)
}

/// Polls update shared GRIB catalogs; registration follows newly discovered
/// level families using the accepted config and the existing reload machinery.
fn grib_registration_changed(state: &AdminState, collections: &[CollectionConfig]) -> bool {
    let engines = state.grib_engines.read().unwrap_or_else(|e| e.into_inner());
    let health = state.health.read().unwrap_or_else(|e| e.into_inner());
    collections.iter().any(|config| {
        let Some(types) = config.grib.as_ref().and_then(|g| g.level_types.as_ref()) else {
            return false;
        };
        let Some(engine) = engines.iter().find(|e| e.collection_id() == config.id) else {
            return false;
        };
        let expected: std::collections::HashSet<_> = engine
            .level_collections()
            .iter()
            .map(|view| view.collection_id().to_owned())
            .collect();
        let actual: std::collections::HashSet<_> = types
            .iter()
            .map(|family| format!("{}-{}", config.id, family.suffix()))
            .filter(|id| health.iter().any(|h| &h.id == id))
            .collect();
        expected != actual
    })
}

/// Polls read a NetCDF collection's variables from its files (#1067): once
/// they differ from the parameters its layer styles were resolved for (a
/// fresh engine has none at load), the collection is registered again with
/// the accepted config, as GRIB level families are.
fn netcdf_registration_changed(state: &AdminState) -> bool {
    let engines = state
        .netcdf_engines
        .read()
        .unwrap_or_else(|e| e.into_inner());
    let registered = state
        .netcdf_parameters
        .read()
        .unwrap_or_else(|e| e.into_inner());
    engines.iter().any(|engine| {
        registered
            .get(engine.collection_id())
            .is_some_and(|params| {
                use ds_core::map_engine::MapEngine;
                *params != engine.raster_info_shared().parameters
            })
    })
}

/// A PVOL source's poll keeps its catalog current, local or remote: once
/// the catalog holds a radar site the source registered no collection for
/// (an empty drop directory filling after an outage, or a radar that starts
/// reporting), the source is registered again with the accepted config and
/// its engine reused (#1462). Only an added site counts: one whose volumes
/// left the catalog keeps its collection, and the recovery pass registers
/// it again as it was ([`EngineReuse::pvol_sites`]), so an outage never
/// removes collections one by one. The exception is opt-in: a site absent for
/// `[odim] forget_sites_after` ([`sites_to_forget`], #1619).
fn pvol_registration_changed(state: &AdminState) -> bool {
    let engines = state
        .odim_volume_engines
        .read()
        .unwrap_or_else(|e| e.into_inner());
    let registered = state.pvol_sites.read().unwrap_or_else(|e| e.into_inner());
    engines.iter().any(|engine| {
        let known = registered.get(engine.collection_id());
        engine
            .sites()
            .iter()
            .any(|(nod, _)| !known.is_some_and(|sites| sites.contains_key(nod)))
    }) || !sites_to_forget(&engines, &registered).is_empty()
}

/// The registered radar sites absent from a source that goes on delivering
/// for its `[odim] forget_sites_after` (#1619), as (source id, `nod`): the
/// next recovery pass drops them.
fn sites_to_forget(
    engines: &[Arc<engine_odim::PolarVolumeEngine>],
    registered: &PvolSites,
) -> std::collections::HashSet<(String, String)> {
    let due = engines.iter().flat_map(|engine| {
        let base = engine.collection_id();
        let sites = registered.get(base);
        let mut due = engine.sites_to_forget();
        due.retain(|nod| sites.is_some_and(|sites| sites.contains_key(nod)));
        due.into_iter().map(move |nod| (base.to_owned(), nod))
    });
    due.collect()
}

fn apply_load(
    state: &AdminState,
    config: Arc<AcceptedLoad>,
    recovery: bool,
) -> Result<ReloadOutcome, ReloadError> {
    let new_style_fp = config.fingerprint;
    let styles_changed = state
        .style_fingerprint
        .load(std::sync::atomic::Ordering::Relaxed)
        != new_style_fp;
    if styles_changed {
        info!("Style configuration changed — dropping rendered and meta-tile caches");
    }
    let reuse = {
        let wms = state.wms.load();
        ReusableCaches {
            rendered: (!styles_changed).then(|| wms.rendered_cache.clone()),
            tile: (!styles_changed).then(|| wms.tile_cache.clone()),
            vector: Some(state.tiles.load().vector_tile_cache.clone()),
            plan_sized: PlanSized::of(&config),
        }
    };

    // Incremental reload (#574): diff the new config against the last
    // accepted one, per collection id, and hand the unchanged collections'
    // live engines to `load_collections` for verbatim reuse — their poll
    // loops keep running, their catalogs stay warm, no remote re-bootstrap.
    // Validation stays all-or-nothing (above); only the build phase is
    // incremental.
    let old_collections = state
        .last_collections
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let live_handles = state
        .engine_handles
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    // `[memory.caches]` (#1313): an engine that checks a process-wide size
    // while it is built checks the size this load gives it. Staged, not
    // applied: a rejected load leaves every size as it was (the guard
    // unstages them, a panic included), an accepted one applies them
    // (`memory_caches::apply`).
    let _staged = crate::memory_caches::stage(config.cache_settings(), config.plans_sizes());
    let reusable = if recovery {
        // Same accepted configuration: preserve static CSV/GeoJSON and their
        // nowcast dependents too. Explicit reload retains its rebuild semantics.
        live_handles.keys().cloned().collect()
    } else {
        // A station grid checked its grid against the grid cache and the
        // computation budget when it was built: one this load's sizes no
        // longer fit is built again, failed with that check's error, rather
        // than shrinking them under it. Its dependents follow it; the
        // grids that still fit keep their engines.
        let mut live = live_handles.clone();
        live.retain(|_, engine| match engine {
            EngineHandle::StationGrid(grid) => grid.fits_the_load(),
            _ => true,
        });
        reusable_collections(&old_collections, &config.collections, &live)
    };
    // Sites a recovery pass drops (#1619); an explicit reload drops every
    // site the catalog lacks.
    let mut forgotten = if recovery {
        sites_to_forget(
            &state
                .odim_volume_engines
                .read()
                .unwrap_or_else(|e| e.into_inner()),
            &state.pvol_sites.read().unwrap_or_else(|e| e.into_inner()),
        )
    } else {
        Default::default()
    };
    let engine_reuse = EngineReuse {
        engines: live_handles
            .iter()
            .filter(|(id, _)| reusable.contains(id.as_str()))
            .map(|(id, e)| (id.clone(), e.clone()))
            .collect(),
        wind: state
            .wind_handles
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|(id, _)| reusable.contains(id.as_str()))
            .map(|(id, w)| (id.clone(), w.clone()))
            .collect(),
        plan_sized: config.plans_sizes(),
        // A recovery pass adds radar sites and drops none (#1462) but the
        // forgotten; an explicit reload registers what each catalog holds.
        pvol_sites: if recovery {
            state
                .pvol_sites
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .filter(|(id, _)| reusable.contains(id.as_str()))
                .map(|(id, sites)| {
                    let mut sites = sites.clone();
                    sites.retain(|nod, _| !forgotten.contains(&(id.clone(), nod.clone())));
                    (id.clone(), sites)
                })
                .collect()
        } else {
            HashMap::new()
        },
    };
    info!(
        "Incremental reload: {} of {} configured collection(s) unchanged — reusing their live engines",
        reusable.len(),
        config.collections.len()
    );

    let mut result = load_collections(
        &config.styles,
        &config.collections,
        &config.style_bundles,
        &config.base_url,
        config.trust_proxy_headers,
        &config.discovery,
        config.render_cache_sizes.clone(),
        reuse,
        engine_reuse,
    );

    // Reload protection counts *fully working* (`Ready`) collections, not
    // just non-`Failed` ones. A `Degraded` placeholder — e.g. an
    // odim-volume source that transiently scanned zero sites, or a postgis
    // collection whose DB is momentarily down — wires no servable routes,
    // so it must not satisfy the guard and let an empty/degraded reload
    // replace a working live registry. (Startup in `main.rs` deliberately
    // uses the looser `!= Failed`: at boot there is no live state to
    // protect, so the server should start degraded and wait for the first
    // poll rather than refuse to boot.)
    let ready = result
        .health
        .iter()
        .filter(|h| h.status == CollectionStatus::Ready)
        .count();

    if ready == 0 && !config.collections.is_empty() {
        // Reject the reload and keep the live state. The old engines were
        // NOT shut down (that happens below, only on accept), so their poll
        // loops keep running and recover on their own — e.g. a transiently
        // unreachable PostGIS DB, or an odim-volume source that momentarily
        // scanned zero sites. The newly-built engines in `result` are simply
        // dropped (their poll loops were never spawned).
        tracing::error!(
            "Reload produced 0 working collections from {} configured. Keeping old state.",
            config.collections.len()
        );
        return Err(ReloadError::NoReadyCollections {
            configured: config.collections.len(),
        });
    }

    // Candidate reuse may be refused by the engine's geometry/product guard.
    // Cache eviction must follow actual reuse, not the optimistic config plan.
    let reusable: std::collections::HashSet<String> = reusable
        .into_iter()
        .filter(
            |id| match (live_handles.get(id), result.engines_by_id.get(id)) {
                (Some(EngineHandle::Nowcast(old)), Some(EngineHandle::Nowcast(new))) => {
                    Arc::ptr_eq(old, new)
                }
                (_, None) => false,
                _ => true,
            },
        )
        .collect();
    result.apply_nowcast_dependency_updates();
    // Applied after the per-collection eviction below: a shrink then keeps
    // the warm entries of reused collections, not those of rebuilt ones.
    let cache_resizes = std::mem::take(&mut result.cache_resizes);

    // Reload accepted: remember the style fingerprint so the NEXT reload
    // can tell whether style config changed again.
    state
        .style_fingerprint
        .store(new_style_fp, std::sync::atomic::Ordering::Relaxed);
    // Learned records (#1356) go with their collection: removed, or no
    // longer fed by WIS2.
    let wis2_fed: std::collections::HashSet<String> = config
        .collections
        .iter()
        .flat_map(ds_core::discovery::learning_ids)
        .collect();
    config
        .discovery
        .learned()
        .retain(|id| wis2_fed.contains(id));

    // Surface a vanished per-site radar in `/health`. A site that was
    // `Ready` in the live registry but is absent from the new scan (its
    // files aged out of the time window, or the radar went offline) would
    // otherwise just disappear from `/collections` with no `/health` trace.
    // Push a `Degraded` entry so monitoring can see it — but only when the
    // site's base source is still configured (a fully-removed source is a
    // config change, not a data gap). Degraded, so it doesn't affect the
    // `ready` guard above. A recovery pass keeps the entry of a site an
    // explicit reload dropped until it serves the site again (#1511). A site
    // it drops itself, forgotten after `forget_sites_after`, leaves
    // `/health` too: a stray one would stay there until a reload (#1619).
    {
        // One whose volumes came back meanwhile is registered as usual.
        forgotten.retain(|(base, nod)| {
            let sites = result.pvol_sites.get(base);
            !sites.is_some_and(|sites| sites.contains_key(nod))
        });
        let forgotten: std::collections::HashSet<String> = forgotten
            .iter()
            .map(|(base, nod)| format!("{base}-{nod}"))
            .collect();
        for id in &forgotten {
            tracing::warn!(
                "Radar site collection '{id}' dropped: no volumes for `forget_sites_after` \
                 while its source delivered others. It is registered again if they return"
            );
        }
        let old_health = state.health.read().unwrap_or_else(|e| e.into_inner());
        let new_ids: std::collections::HashSet<&str> =
            result.health.iter().map(|h| h.id.as_str()).collect();
        let new_bases: Vec<String> = result
            .odim_volume_engines
            .iter()
            .map(|e| e.collection_id().to_string())
            .collect();
        let vanished: Vec<(String, bool)> = old_health
            .iter()
            .filter(|h| {
                (h.engine_type == "odim-volume" && h.status == CollectionStatus::Ready)
                    || (recovery && is_absent_radar_site(h))
            })
            .filter(|h| !new_ids.contains(h.id.as_str()) && !forgotten.contains(&h.id))
            .filter(|h| {
                // `{base}-{nod}` where `nod` is plain alphanumeric (no `-`).
                // Require the suffix after the base to be exactly `-{nod}`,
                // not merely to start with `-`, so a still-present base
                // `radar` doesn't claim a vanished site from a removed
                // `radar-fi` source: `radar-fi-x`.strip_prefix(`radar`) =
                // `-fi-x`, whose nod part `fi-x` is not alphanumeric.
                new_bases.iter().any(|b| {
                    h.id.strip_prefix(b.as_str()).is_some_and(|r| {
                        r.strip_prefix('-').is_some_and(|nod| {
                            !nod.is_empty() && nod.bytes().all(|c| c.is_ascii_alphanumeric())
                        })
                    })
                })
            })
            .map(|h| (h.id.clone(), h.status == CollectionStatus::Ready))
            .collect();
        drop(old_health);
        for (id, newly) in vanished {
            if newly {
                tracing::warn!(
                    "Reload: radar site collection '{id}' is no longer present in the scan"
                );
            }
            result.health.push(absent_radar_site(id));
        }
    }

    // Reload accepted — rotate poll loops by Arc identity (#574): an engine
    // present in the OLD list but not the new was removed or rebuilt — shut
    // it down. One present only in the NEW list was freshly built — spawn its
    // poll loop on the dedicated background runtime so its blocking I/O never
    // parks a request-serving worker (#221; the postgis metadata loop and the
    // nowcast generation loop have the same requirement — Critical Rule 7).
    // A REUSED engine appears in both lists and gets NEITHER: shutting it
    // down would kill its live loop, respawning would double-poll (#442).
    //
    // With `$take_over`, a new engine first takes over the state of the
    // removed engine of its collection (#1036: a rebuilt WIS2 CAP or BUFR
    // collection, whose new engine restored only the last periodic
    // snapshot while the old one kept receiving). Every removed engine is
    // shut down before that, which ends its ingest, and the new engine's
    // poll loop has not started: everything the old engine received moves
    // over, and the swap below serves it at once. A rejected reload never
    // gets here, so its live engines keep running untouched.
    let mut shut_down = 0usize;
    let mut spawned = 0usize;
    macro_rules! rotate_poll_loops {
        ($field:ident $(, $take_over:ident)?) => {{
            let old = state
                .$field
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let (removed, added) = diff_by_identity(&old, &result.$field);
            shut_down += removed.len();
            spawned += added.len();
            for engine in &removed {
                engine.shutdown();
            }
            for engine in &added {
                $(
                    if let Some(replaced) = removed
                        .iter()
                        .find(|r| r.collection_id() == engine.collection_id())
                    {
                        engine.$take_over(replaced);
                    }
                )?
                crate::poll_loops::spawn(engine);
            }
        }};
    }
    rotate_poll_loops!(geotiff_engines);
    rotate_poll_loops!(querydata_engines);
    rotate_poll_loops!(grib_engines);
    rotate_poll_loops!(zarr_engines);
    rotate_poll_loops!(satellite_engines);
    rotate_poll_loops!(netcdf_engines);
    rotate_poll_loops!(odim_engines);
    rotate_poll_loops!(odim_volume_engines);
    rotate_poll_loops!(cap_engines, take_over);
    rotate_poll_loops!(bufr_engines, take_over);
    rotate_poll_loops!(postgis_engines);
    rotate_poll_loops!(nowcast_engines);
    rotate_poll_loops!(station_grid_engines);
    rotate_poll_loops!(period_engines);
    info!(
        "Incremental reload: {shut_down} old poll engine(s) shut down, {spawned} new spawned, \
         {} reused",
        reusable.len()
    );

    // Keep handles to the shared render caches for the post-swap eviction
    // below (the states are moved into the swap).
    let rendered_cache = result.wms_state.rendered_cache.clone();
    let tile_cache = result.wms_state.tile_cache.clone();
    let vector_cache = result.tiles_state.vector_tile_cache.clone();
    let rendered_before =
        render_label_sets(&state.wms.load(), &state.maps.load(), &state.tiles.load());
    let rendered_after =
        render_label_sets(&result.wms_state, &result.maps_state, &result.tiles_state);

    // Atomically swap state
    state.edr.store(Arc::new(result.edr_state));
    state.features.store(Arc::new(result.features_state));
    // Re-derive MCP state from the freshly swapped Features registry, so a
    // reloaded collection reaches the tools too (the #442 lesson, applied to
    // state rather than poll loops).
    if let Some(mcp) = &state.mcp {
        mcp.state
            .store(Arc::new(mcp_state_from(&state.features.load())));
    }
    // Honour an enable/disable flip from the reloaded config. The token and
    // rate limit are still fixed at boot — rotating either needs a restart,
    // which is stated in the config docs.
    // One-directional by construction: the /mcp route and its guard are built
    // once at boot, so a reload can turn MCP OFF (and back on again), but
    // cannot introduce it on a server that started without it. Enabling for
    // the first time needs a restart — say so rather than let the reload
    // report success and change nothing.
    match (&state.mcp, config.mcp_enabled) {
        (Some(McpWiring { auth, .. }), enabled) => {
            if enabled != auth.is_enabled() {
                tracing::warn!(
                    "MCP endpoint {} by reload",
                    if enabled { "re-enabled" } else { "disabled" }
                );
            }
            auth.set_enabled(enabled);
        }
        (None, true) => tracing::warn!(
            "[mcp] enabled = true but MCP was not wired at startup; \
             enabling it requires a restart, not a reload"
        ),
        (None, false) => {}
    }
    state.wms.store(Arc::new(result.wms_state));
    state.maps.store(Arc::new(result.maps_state));
    state.tiles.store(Arc::new(result.tiles_state));
    state.tiles_3d.store(Arc::new(result.tiles_3d_state));
    state.served_by.store(Arc::new(result.served_by));

    // Cache hygiene for the incremental path (#574): a collection that was
    // live before this reload but was NOT reused (config changed, removed,
    // or rebuilt via a dependency) can produce different bytes under its old
    // cache keys — the keys carry no config/palette content. Evict exactly
    // those collections' entries; every reused collection stays warm. When
    // the style fingerprint changed, the rendered/tile caches were already
    // rebuilt empty above and this is a no-op for them. (A render already in
    // flight on the old registry can still insert a stale entry between this
    // sweep and its completion — the same narrow window the previous
    // drop-everything behavior had; closing it would need config-versioned
    // cache keys.)
    // A reused NetCDF collection whose layers changed (its first poll found
    // its variables) has new styles: its tiles drawn before are stale too.
    let restyled: Vec<String> = {
        let mut registered = state
            .netcdf_parameters
            .write()
            .unwrap_or_else(|e| e.into_inner());
        let restyled = result
            .netcdf_parameters
            .iter()
            .filter(|(id, params)| registered.get(*id).is_some_and(|old| old != *params))
            .map(|(id, _)| id.clone())
            .collect();
        *registered = std::mem::take(&mut result.netcdf_parameters);
        restyled
    };
    let stale: Vec<&str> = old_collections
        .keys()
        .filter(|id| !reusable.contains(id.as_str()))
        .map(String::as_str)
        .chain(restyled.iter().map(String::as_str))
        .collect();
    // Batch form: `retain` visits every cache entry, so one combined pass
    // per cache instead of one pass per stale collection.
    rendered_cache.evict_collections(&stale);
    tile_cache.evict_collections(&stale);
    vector_cache.evict_collections(&stale);
    // A rebuilt or removed collection's caches start from their grant, not
    // the elastic offset the old ones had (#1314).
    crate::governor::forget_elastic(&stale);
    if !stale.is_empty() {
        info!(
            "Evicted cached tiles for {} rebuilt, removed or restyled collection(s)",
            stale.len()
        );
    }
    apply_cache_resizes(cache_resizes);
    // `[memory.caches]` (#1313): the process-wide caches and budgets take
    // the accepted config's sizes in place, before the plan is fitted.
    crate::memory_caches::apply(config.cache_settings(), config.plans_sizes());
    // Metric-label hygiene (#446): only REMOVED collections lose their
    // render-latency series; a rebuilt one keeps its history. (A render in
    // flight on the old registry can re-create a series after this — the
    // same narrow window as the cache sweep above.)
    prune_render_duration(&rendered_before, &rendered_after);

    // Remember this load's config + engines as the diff basis and reuse pool
    // for the NEXT incremental reload.
    *state
        .last_collections
        .write()
        .unwrap_or_else(|e| e.into_inner()) = config
        .collections
        .iter()
        .map(|c| (c.id.clone(), c.clone()))
        .collect();
    *state
        .engine_handles
        .write()
        .unwrap_or_else(|e| e.into_inner()) = std::mem::take(&mut result.engines_by_id);
    *state
        .wind_handles
        .write()
        .unwrap_or_else(|e| e.into_inner()) = std::mem::take(&mut result.wind_by_id);

    *state
        .accepted_load
        .write()
        .unwrap_or_else(|e| e.into_inner()) = Some(config.clone());

    // Update health
    update_health_gauges(&result.health);
    *state.health.write().unwrap_or_else(|e| e.into_inner()) = result.health.clone();

    // Update engine lists
    *state
        .geotiff_engines
        .write()
        .unwrap_or_else(|e| e.into_inner()) = result.geotiff_engines;
    *state
        .querydata_engines
        .write()
        .unwrap_or_else(|e| e.into_inner()) = result.querydata_engines;
    *state
        .grib_engines
        .write()
        .unwrap_or_else(|e| e.into_inner()) = result.grib_engines;
    *state
        .zarr_engines
        .write()
        .unwrap_or_else(|e| e.into_inner()) = result.zarr_engines;
    *state
        .satellite_engines
        .write()
        .unwrap_or_else(|e| e.into_inner()) = result.satellite_engines;
    *state
        .netcdf_engines
        .write()
        .unwrap_or_else(|e| e.into_inner()) = result.netcdf_engines;
    *state
        .odim_engines
        .write()
        .unwrap_or_else(|e| e.into_inner()) = result.odim_engines;
    *state
        .odim_volume_engines
        .write()
        .unwrap_or_else(|e| e.into_inner()) = result.odim_volume_engines;
    *state.pvol_sites.write().unwrap_or_else(|e| e.into_inner()) = result.pvol_sites;
    *state.cap_engines.write().unwrap_or_else(|e| e.into_inner()) = result.cap_engines;
    *state
        .bufr_engines
        .write()
        .unwrap_or_else(|e| e.into_inner()) = result.bufr_engines;
    *state
        .postgis_engines
        .write()
        .unwrap_or_else(|e| e.into_inner()) = result.postgis_engines;
    *state
        .nowcast_engines
        .write()
        .unwrap_or_else(|e| e.into_inner()) = result.nowcast_engines;
    *state
        .station_grid_engines
        .write()
        .unwrap_or_else(|e| e.into_inner()) = result.station_grid_engines;
    *state
        .period_engines
        .write()
        .unwrap_or_else(|e| e.into_inner()) = result.period_engines;

    // Recount from the final `result.health` — the vanished-site block above
    // appends `Degraded` entries after the guard's `ready` was computed, so
    // count here to keep the response in sync with the `collections` array.
    let ready = result
        .health
        .iter()
        .filter(|h| h.status == CollectionStatus::Ready)
        .count();
    let degraded = result
        .health
        .iter()
        .filter(|h| h.status == CollectionStatus::Degraded)
        .count();
    info!(
        "Reload complete: {ready} ready ({degraded} degraded) of {} configured",
        config.collections.len()
    );
    // Metric-label hygiene for every per-collection family (#1307): a
    // removed collection's series go, a rebuilt one's stay. After the
    // engine lists, so no scrape re-creates them from the old ones.
    let removed: HashSet<&str> = old_collections
        .keys()
        .filter(|id| !config.collections.iter().any(|c| &c.id == *id))
        .map(String::as_str)
        .collect();
    prune_collection_series(&removed);
    crate::cache_plan::register_render_caches(state);
    crate::cache_plan::log(
        state,
        if recovery {
            crate::cache_plan::Occasion::Recovery
        } else {
            crate::cache_plan::Occasion::Reload
        },
    );

    // `ready` = fully-working collections; `degraded` wire no servable routes
    // (e.g. an empty odim-volume source) but aren't failures.
    Ok(ReloadOutcome {
        ready,
        degraded,
        configured: config.collections.len(),
        health: result.health,
    })
}

/// The configured ids a load registered with any API, from its states'
/// collection maps (#317).
fn registered_ids<'a>(
    edr: &'a EdrState,
    features: &'a FeaturesState,
    wms: &'a WmsState,
    maps: &'a MapsState,
    tiles: &'a TilesState,
    tiles_3d: &'a api_3dtiles::TilesState3d,
) -> impl Iterator<Item = &'a String> {
    edr.collections
        .keys()
        .chain(features.collections.keys())
        .chain(wms.collections.keys())
        .chain(maps.collections.keys())
        .chain(tiles.collections.keys())
        .chain(tiles.feature_collections.keys())
        .chain(tiles_3d.collections.keys())
}

/// Insert a clone of every entry of `from` into `into`.
fn extend_cloned<K, V>(into: &mut HashMap<K, V>, from: &HashMap<K, V>)
where
    K: Clone + Eq + std::hash::Hash,
    V: Clone,
{
    into.extend(from.iter().map(|(k, v)| (k.clone(), v.clone())));
}

impl LoadResult {
    /// The collection ids this load registered with any API.
    fn registered_ids(&self) -> HashSet<String> {
        registered_ids(
            &self.edr_state,
            &self.features_state,
            &self.wms_state,
            &self.maps_state,
            &self.tiles_state,
            &self.tiles_3d_state,
        )
        .cloned()
        .collect()
    }

    /// Drop every engine this load built, with what would run or reuse them:
    /// a startup load whose every id another collection took (#317).
    fn drop_engines(&mut self) {
        self.geotiff_engines.clear();
        self.querydata_engines.clear();
        self.grib_engines.clear();
        self.zarr_engines.clear();
        self.satellite_engines.clear();
        self.netcdf_engines.clear();
        self.netcdf_parameters.clear();
        self.odim_engines.clear();
        self.odim_volume_engines.clear();
        self.pvol_sites.clear();
        self.cap_engines.clear();
        self.bufr_engines.clear();
        self.postgis_engines.clear();
        self.nowcast_engines.clear();
        self.station_grid_engines.clear();
        self.period_engines.clear();
        self.engines_by_id.clear();
        self.wind_by_id.clear();
    }

    /// Take `ids` out of every registry of this load, their layers' styles
    /// (`{id}` and `{id}/{parameter}`) included: a startup load whose
    /// collection id another load registered first (#317).
    fn drop_ids(&mut self, ids: &HashSet<String>) {
        let keep = |id: &String| !ids.contains(id);
        let keep_layer = |layer: &String| {
            !ids.contains(layer.split_once('/').map_or(layer.as_str(), |(id, _)| id))
        };
        let edr = &mut self.edr_state;
        edr.engines.retain(|id, _| keep(id));
        edr.feature_engines.retain(|id, _| keep(id));
        edr.collections.retain(|id, _| keep(id));
        edr.styles.retain(|layer, _| keep_layer(layer));
        let features = &mut self.features_state;
        features.engines.retain(|id, _| keep(id));
        features.collections.retain(|id, _| keep(id));
        features.vector_tileset_ids.retain(keep);
        features.collection_pages.retain(|id, _| keep(id));
        let wms = &mut self.wms_state;
        wms.engines.retain(|id, _| keep(id));
        wms.point_engines.retain(|id, _| keep(id));
        wms.collections.retain(|id, _| keep(id));
        wms.styles.retain(|layer, _| keep_layer(layer));
        let maps = &mut self.maps_state;
        maps.engines.retain(|id, _| keep(id));
        maps.collections.retain(|id, _| keep(id));
        maps.styles.retain(|layer, _| keep_layer(layer));
        maps.map_tileset_ids.retain(keep);
        let tiles = &mut self.tiles_state;
        tiles.map_engines.retain(|id, _| keep(id));
        tiles.collections.retain(|id, _| keep(id));
        tiles.styles.retain(|layer, _| keep_layer(layer));
        tiles.feature_engines.retain(|id, _| keep(id));
        tiles.feature_collections.retain(|id, _| keep(id));
        let tiles_3d = &mut self.tiles_3d_state;
        tiles_3d.volume_engines.retain(|id, _| keep(id));
        tiles_3d.collections.retain(|id, _| keep(id));
        tiles_3d.quantity_styles.retain(|id, _| keep(id));
        tiles_3d.collection_pages.retain(|id, _| keep(id));
        self.served_by.retain(|id, _| keep(id));
    }
}

impl ReusableCaches {
    /// The render caches every load of one startup registers its
    /// collections over (#317): the live registries' own, as they are, with
    /// no resize staged.
    fn shared(state: &ServerState) -> Self {
        let wms = state.wms.load();
        Self {
            rendered: Some(wms.rendered_cache.clone()),
            tile: Some(wms.tile_cache.clone()),
            vector: Some(state.tiles.load().vector_tile_cache.clone()),
            plan_sized: PlanSized {
                rendered: true,
                tile: true,
                vector: true,
            },
        }
    }
}

/// Build `collection` for the startup load (#317) from the accepted config,
/// on its own: over the render caches the live registries hold, reading
/// the engines of its sources from `built`, and with the PostGIS pools
/// every load of the startup shares. Blocking, like [`load_collections`]:
/// call it on the poll runtime, never on a request worker.
pub(crate) fn load_for_startup(
    state: &ServerState,
    config: &AcceptedLoad,
    collection: &CollectionConfig,
    built: &BuiltSources,
    pools: &Mutex<engine_postgis::pool::PoolRegistry>,
) -> LoadResult {
    load_collections_scoped(
        &config.styles,
        std::slice::from_ref(collection),
        &config.style_bundles,
        &config.base_url,
        config.trust_proxy_headers,
        &config.discovery,
        config.render_cache_sizes.clone(),
        ReusableCaches::shared(state),
        EngineReuse::default(),
        LoadScope {
            all: &config.collections,
            built,
            pools: Some(pools),
        },
    )
}

/// Publish `part`, the startup load of `configured` (#317), to the live
/// registries: its engines join the engine lists with their poll loops
/// spawned on the poll runtime, its collections join every API's registry
/// and the MCP tools, and its health entries replace the collection's
/// `loading` entry, in that order, so `/health` never lists a collection
/// the APIs do not serve yet. Each registry is swapped once with `rcu`, so a
/// request sees the collection in all of an API's maps or in none, and the
/// collections other loads published stay.
///
/// A registered id another load published first (a radar site
/// `{base}-{nod}` and a collection named so) keeps that owner, which the
/// startup load makes the one one load registers first
/// ([`crate::startup::dependencies`]): it is dropped from `part` and its
/// health entry fails. A load every registered id of which collided serves
/// nothing: its engines are dropped, no poll loop runs for them. What is
/// published joins `built`, for the derived collections loaded later.
///
/// The caller serializes publishes under `reload_lock`.
pub(crate) fn publish_load(
    state: &ServerState,
    configured: &CollectionConfig,
    mut part: LoadResult,
    built: &mut BuiltSources,
) {
    // A startup load reuses nothing, so neither is staged; applied as a
    // reload applies them should that change.
    part.apply_nowcast_dependency_updates();
    apply_cache_resizes(std::mem::take(&mut part.cache_resizes));

    let taken: HashSet<String> = {
        let (edr, features, wms) = (state.edr.load(), state.features.load(), state.wms.load());
        let (maps, tiles, tiles_3d) =
            (state.maps.load(), state.tiles.load(), state.tiles_3d.load());
        registered_ids(&edr, &features, &wms, &maps, &tiles, &tiles_3d)
            .cloned()
            .collect()
    };
    let registered = part.registered_ids();
    let collides: HashSet<String> = registered
        .iter()
        .filter(|id| taken.contains(*id))
        .cloned()
        .collect();
    let serves_nothing = !collides.is_empty() && collides.len() == registered.len();
    if !collides.is_empty() {
        tracing::error!(
            "Collection '{}': {:?} already registered by another collection — skipping {}",
            configured.id,
            collides,
            if serves_nothing {
                "the collection"
            } else {
                "them"
            }
        );
        part.drop_ids(&collides);
        for h in part.health.iter_mut().filter(|h| collides.contains(&h.id)) {
            h.status = CollectionStatus::Failed;
            // One load's words for a radar site whose id was taken first.
            h.error = Some(if h.id == configured.id {
                id_taken_error(
                    &h.id,
                    &state.pvol_sites.read().unwrap_or_else(|e| e.into_inner()),
                )
            } else {
                "derived id collides with an already-registered collection".into()
            });
        }
    }
    if serves_nothing {
        // Nothing of it is served: no engine, poll loop or reuse entry.
        part.drop_engines();
    } else {
        built.add(configured, &part);
    }

    // Engines first: their poll loops run from now on.
    macro_rules! publish_engines {
        ($($field:ident),* $(,)?) => {$(
            for engine in &part.$field {
                crate::poll_loops::spawn(engine);
            }
            state
                .$field
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .extend(std::mem::take(&mut part.$field));
        )*};
    }
    publish_engines!(
        geotiff_engines,
        querydata_engines,
        grib_engines,
        zarr_engines,
        satellite_engines,
        netcdf_engines,
        odim_engines,
        odim_volume_engines,
        cap_engines,
        bufr_engines,
        postgis_engines,
        nowcast_engines,
        station_grid_engines,
        period_engines,
    );
    state
        .netcdf_parameters
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .extend(std::mem::take(&mut part.netcdf_parameters));
    state
        .pvol_sites
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .extend(std::mem::take(&mut part.pvol_sites));
    state
        .engine_handles
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .extend(std::mem::take(&mut part.engines_by_id));
    state
        .wind_handles
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .extend(std::mem::take(&mut part.wind_by_id));

    // Then the registries, one swap each.
    state.edr.rcu(|live| {
        let mut next = EdrState::clone(live);
        let part = &part.edr_state;
        extend_cloned(&mut next.engines, &part.engines);
        extend_cloned(&mut next.feature_engines, &part.feature_engines);
        extend_cloned(&mut next.collections, &part.collections);
        extend_cloned(&mut next.styles, &part.styles);
        next
    });
    state.features.rcu(|live| {
        let mut next = FeaturesState::clone(live);
        let part = &part.features_state;
        extend_cloned(&mut next.engines, &part.engines);
        extend_cloned(&mut next.collections, &part.collections);
        next.vector_tileset_ids
            .extend(part.vector_tileset_ids.iter().cloned());
        extend_cloned(&mut next.collection_pages, &part.collection_pages);
        next
    });
    if let Some(mcp) = &state.mcp {
        mcp.state
            .store(Arc::new(mcp_state_from(&state.features.load())));
    }
    state.wms.rcu(|live| {
        let mut next = WmsState::clone(live);
        let part = &part.wms_state;
        extend_cloned(&mut next.engines, &part.engines);
        extend_cloned(&mut next.point_engines, &part.point_engines);
        extend_cloned(&mut next.collections, &part.collections);
        extend_cloned(&mut next.styles, &part.styles);
        next
    });
    state.maps.rcu(|live| {
        let mut next = MapsState::clone(live);
        let part = &part.maps_state;
        extend_cloned(&mut next.engines, &part.engines);
        extend_cloned(&mut next.collections, &part.collections);
        extend_cloned(&mut next.styles, &part.styles);
        next.map_tileset_ids
            .extend(part.map_tileset_ids.iter().cloned());
        next
    });
    state.tiles.rcu(|live| {
        let mut next = TilesState::clone(live);
        let part = &part.tiles_state;
        extend_cloned(&mut next.map_engines, &part.map_engines);
        extend_cloned(&mut next.collections, &part.collections);
        extend_cloned(&mut next.styles, &part.styles);
        extend_cloned(&mut next.feature_engines, &part.feature_engines);
        extend_cloned(&mut next.feature_collections, &part.feature_collections);
        next
    });
    state.tiles_3d.rcu(|live| {
        let mut next = api_3dtiles::TilesState3d::clone(live);
        let part = &part.tiles_3d_state;
        extend_cloned(&mut next.volume_engines, &part.volume_engines);
        extend_cloned(&mut next.collections, &part.collections);
        extend_cloned(&mut next.quantity_styles, &part.quantity_styles);
        extend_cloned(&mut next.collection_pages, &part.collection_pages);
        next
    });
    state.served_by.rcu(|live| {
        let mut next = api_common::shared::ServedByMap::clone(live);
        extend_cloned(&mut next, &part.served_by);
        next
    });

    // Health last: the collection's `loading` entry gives way to what its
    // load reports, in its place in the config's order.
    let mut health = state.health.write().unwrap_or_else(|e| e.into_inner());
    let entries = std::mem::take(&mut part.health);
    match health
        .iter()
        .position(|h| h.id == configured.id && h.status == CollectionStatus::Loading)
    {
        Some(at) => {
            health.splice(at..=at, entries);
        }
        None => health.extend(entries),
    }
    update_health_gauges(&health);
}

/// The health `/health` reports and the `collections_*` gauges count: the
/// load/reload snapshot with every live signal applied on top (#990). One
/// function so the endpoint and the gauges cannot drift — the gauges used to
/// keep the boot snapshot until the next reload.
///
/// Cheap enough for every `/metrics` scrape: one clone of the snapshot plus
/// O(collections) atomic/`ArcSwap` reads, no I/O. Each lock is taken and
/// released on its own, never nested.
pub(crate) fn effective_health(state: &ServerState) -> Vec<CollectionHealth> {
    let mut health = state
        .health
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone();

    // Reflect LIVE postgis health (the 30s SELECT 1 ping) over the boot snapshot,
    // so a DB that went down after startup flips to `degraded` and one that
    // recovered flips back (#110), and a station list cut at `max_locations`
    // degrades a reachable collection (#1061). A `Failed` collection has no
    // engine (couldn't construct), so it's absent from the live map and keeps
    // its boot status. `live_health()` is `None` until the first ping completes
    // (unless the list is cut) — so a boot-degraded collection keeps that boot
    // status instead of the optimistic `ready` seed during the load→first-ping
    // window.
    {
        let engines = state
            .postgis_engines
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let live: HashMap<&str, engine_postgis::LiveHealth> = engines
            .iter()
            .filter_map(|e| Some((e.collection_id(), e.live_health()?)))
            .collect();
        // A `loading` entry stays the startup load's until it publishes the
        // collection's own (#317): the engine is listed a moment before.
        for h in health
            .iter_mut()
            .filter(|h| h.engine_type == "postgis" && h.status != CollectionStatus::Loading)
        {
            if let Some(&s) = live.get(h.id.as_str()) {
                apply_postgis_live_health(h, s);
            }
        }
    }

    // Generic live override for engines exposing `ds_core::health::LiveStatus`
    // (CAP in WIS2 mode, BUFR, GRIB with `[grib.wis2]`; `None` = no live signal,
    // keep the boot snapshot).
    {
        let mut live: HashMap<String, ds_core::health::LiveStatus> = HashMap::new();
        for e in state
            .cap_engines
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
        {
            if let Some(s) = e.live_health() {
                live.insert(e.collection_id().to_string(), s);
            }
        }
        for e in state
            .bufr_engines
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
        {
            if let Some(s) = e.live_health() {
                live.insert(e.collection_id().to_string(), s);
            }
        }
        for e in state
            .satellite_engines
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
        {
            if let Some(s) = e.live_health() {
                live.insert(e.collection_id().to_string(), s);
            }
        }
        for e in state
            .netcdf_engines
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
        {
            if let Some(s) = e.live_health() {
                live.insert(e.collection_id().to_string(), s);
            }
        }
        for e in state
            .grib_engines
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
        {
            live.extend(e.live_health());
        }
        for h in health.iter_mut().filter(|h| {
            matches!(
                h.engine_type.as_str(),
                "cap" | "bufr" | "satellite" | "netcdf" | "grib"
            ) && h.status != CollectionStatus::Loading
        }) {
            match live.get(h.id.as_str()) {
                Some(ds_core::health::LiveStatus::Ready) => {
                    h.status = CollectionStatus::Ready;
                    h.error = None;
                }
                Some(&live) => {
                    h.status = CollectionStatus::Degraded;
                    h.error = live.degraded_reason();
                }
                None => {}
            }
        }
    }

    // Nowcast: the boot `Degraded ("waiting for first nowcast generation")`
    // flips to `Ready` once a generation exists. Generations that keep
    // failing degrade it, whether or not earlier ones are served (#1616).
    {
        let engines = state
            .nowcast_engines
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let live: HashMap<&str, (bool, Option<String>)> = engines
            .iter()
            .map(|e| (e.collection_id(), (e.has_data(), e.degraded_reason())))
            .collect();
        for h in health
            .iter_mut()
            .filter(|h| h.engine_type == "nowcast" && h.status != CollectionStatus::Loading)
        {
            match live.get(h.id.as_str()) {
                Some((_, Some(reason))) => {
                    h.status = CollectionStatus::Degraded;
                    h.error = Some(reason.clone());
                }
                Some((true, None)) => {
                    h.status = CollectionStatus::Ready;
                    h.error = None;
                }
                _ => {}
            }
        }
    }

    // Station grid: the boot `Degraded` ("waiting for the first
    // observations") flips to `Ready` once the source has an analysis time.
    {
        let engines = state
            .station_grid_engines
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let has_data: HashMap<&str, bool> = engines
            .iter()
            .map(|e| (e.collection_id(), e.has_data()))
            .collect();
        // What a grid still waits for (#1206: its terrain or mask).
        let waiting: HashMap<&str, String> = engines
            .iter()
            .filter_map(|e| Some((e.collection_id(), e.waiting_for()?)))
            .collect();
        for h in health
            .iter_mut()
            .filter(|h| h.engine_type == "station-grid" && h.status != CollectionStatus::Loading)
        {
            if has_data.get(h.id.as_str()).copied().unwrap_or(false) {
                h.status = CollectionStatus::Ready;
                h.error = None;
            } else if let Some(reason) = waiting.get(h.id.as_str()) {
                h.error = Some(reason.clone());
            }
        }
    }

    // Period products (#1379): degraded until a window is served; the
    // reason names the windows not served and why.
    {
        let engines = state
            .period_engines
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let live: HashMap<&str, (bool, Option<String>)> = engines
            .iter()
            .map(|e| (e.collection_id(), (e.has_data(), e.waiting_for())))
            .collect();
        for h in health
            .iter_mut()
            .filter(|h| h.engine_type == "period" && h.status != CollectionStatus::Loading)
        {
            if let Some((has_data, waiting)) = live.get(h.id.as_str()) {
                h.status = if *has_data {
                    CollectionStatus::Ready
                } else {
                    CollectionStatus::Degraded
                };
                h.error = if *has_data { None } else { waiting.clone() };
            }
        }
    }

    // PVOL radar sites (#1511): a site whose volumes left its source's
    // catalog keeps its collection (#1462) but serves no data, so it is
    // `Degraded` with the message an explicit reload gives the site it
    // drops, and `Ready` again once a poll finds its volumes. Live only:
    // the snapshot keeps a registered site `Ready`, so neither the
    // zero-`Ready` reload guard nor the recovery loop's back-off counts it.
    {
        let present: HashMap<String, HashSet<String>> = state
            .odim_volume_engines
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|e| {
                let nods = e.sites().into_iter().map(|(nod, _)| nod).collect();
                (e.collection_id().to_owned(), nods)
            })
            .collect();
        let absent: HashSet<String> = state
            .pvol_sites
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter_map(|(base, sites)| Some((base, sites, present.get(base)?)))
            .flat_map(|(base, sites, present)| {
                sites
                    .keys()
                    .filter(|nod| !present.contains(*nod))
                    .map(move |nod| format!("{base}-{nod}"))
            })
            .collect();
        for h in health.iter_mut().filter(|h| {
            h.engine_type == "odim-volume"
                && h.status == CollectionStatus::Ready
                && absent.contains(&h.id)
        }) {
            *h = absent_radar_site(std::mem::take(&mut h.id));
        }
    }

    // Last, over any engine's own verdict: a poll loop that keeps panicking.
    crate::poll_loops::degrade_panicking(state, &mut health);
    health
}

/// Why `/health` lists a radar site `Degraded`: no volume of it is in its
/// source's catalog. One message (#1511), whether the site kept its
/// collection ([`effective_health`]) or an explicit reload dropped it
/// ([`apply_load`]).
pub(crate) const RADAR_SITE_ABSENT: &str = "site no longer present in the latest scan";

/// The `/health` entry of radar site collection `id` while its volumes are
/// absent from the catalog ([`RADAR_SITE_ABSENT`]).
fn absent_radar_site(id: String) -> CollectionHealth {
    CollectionHealth {
        id,
        engine_type: "odim-volume".into(),
        status: CollectionStatus::Degraded,
        error: Some(RADAR_SITE_ABSENT.into()),
    }
}

/// Whether `h` is an [`absent_radar_site`] entry: a radar site whose volumes
/// are away, which no recovery pass can bring back.
fn is_absent_radar_site(h: &CollectionHealth) -> bool {
    h.engine_type == "odim-volume"
        && h.status == CollectionStatus::Degraded
        && h.error.as_deref() == Some(RADAR_SITE_ABSENT)
}

/// A postgis collection's entry in the load/reload snapshot: degraded only
/// for an unreachable database or pending/invalid schema validation. A station
/// list cut at `max_locations` (#1061) is still served, so it stays `Ready`
/// here and `effective_health`
/// reports it live: kept out of the snapshot, it cannot mask a later
/// database outage (an `Unreachable` verdict keeps a recorded error), and a
/// reload of cut collections still passes the zero-`Ready` guard.
fn postgis_load_status(
    live: Option<engine_postgis::LiveHealth>,
) -> (CollectionStatus, Option<String>) {
    match live {
        Some(
            live @ (engine_postgis::LiveHealth::Unreachable
            | engine_postgis::LiveHealth::ValidationPending
            | engine_postgis::LiveHealth::SchemaInvalid),
        ) => (CollectionStatus::Degraded, live.degraded_reason()),
        _ => (CollectionStatus::Ready, None),
    }
}

/// One postgis collection's live verdict over its boot/reload entry. An
/// unreachable database keeps a boot error already recorded (the boot
/// refresh's failure says more); a station list cut at `max_locations`
/// (#1061) names the cap, replacing any boot error, since the refresh that
/// cut it succeeded.
fn apply_postgis_live_health(h: &mut CollectionHealth, live: engine_postgis::LiveHealth) {
    match live {
        engine_postgis::LiveHealth::Ready => {
            h.status = CollectionStatus::Ready;
            h.error = None;
        }
        engine_postgis::LiveHealth::Unreachable => {
            h.status = CollectionStatus::Degraded;
            if h.error.is_none() {
                h.error = live.degraded_reason();
            }
        }
        engine_postgis::LiveHealth::LocationsTruncated { .. }
        | engine_postgis::LiveHealth::ValidationPending
        | engine_postgis::LiveHealth::SchemaInvalid => {
            h.status = CollectionStatus::Degraded;
            h.error = live.degraded_reason();
        }
    }
}

/// Set the `collections_*` gauges from [`effective_health`] — the same live
/// view `/health` reports, so a collection degraded at boot leaves the count
/// once it recovers rather than at the next reload (#990). Every `/metrics`
/// scrape calls this.
pub(crate) fn refresh_health_gauges(state: &ServerState) -> HealthCounts {
    update_health_gauges(&effective_health(state))
}

/// What `/health` reports as `data_age_secs` and `/metrics` as
/// `collection_data_age_seconds`, per collection id (#1007): now minus the
/// newest data the collection serves, in whole seconds. Never the time since
/// a poll: a stalled feeder leaves its files in place, and a poll that finds
/// them again says nothing about how old they are. Per engine:
///
/// - GeoTIFF: the newest timestep in the catalog.
/// - QueryData: the newest run's origin (reference) time.
/// - BUFR: the newest report held.
/// - Satellite: the newest scan start.
/// - NetCDF: the newest run's reference time, or the newest valid time of
///   files without runs.
/// - Nowcast: the latest generation's anchor frame.
/// - PVOL: each radar site collection's newest volume (#193).
///
/// Every collection of these engines is listed, with `None` while it holds
/// no data: it never loaded any, or all of it aged out of a satellite
/// `time_window` or a BUFR `retention` (#1055). Other engines are absent
/// (`ds_core::config::DATA_AGE_ENGINES` lists these). An age is negative
/// when the newest data lies in the future. Each comes with the interval
/// its data is expected at (#1375), from the same engine timeline: the
/// collection's `expected_interval`, else the engine's measured spacing.
/// The collection's delivery delay comes with them (#1389), the median the
/// delay tracker last published ([`crate::delivery_delay`]).
/// One function so the endpoint and the gauges cannot drift:
/// O(collections) snapshot reads, no I/O, each lock taken and released on
/// its own.
pub(crate) fn collection_data_ages(state: &ServerState) -> Vec<DataAge> {
    let now = chrono::Utc::now();
    let overrides: HashMap<String, chrono::Duration> = state
        .last_collections
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter_map(|(id, config)| Some((id.clone(), config.expected_interval_override()?)))
        .collect();
    let delays = state.delivery_delays.medians();
    data_timelines(state)
        .iter()
        .map(|timeline| {
            let id = timeline.id();
            let interval = overrides.get(id).copied().or_else(|| timeline.interval());
            DataAge {
                id: id.to_owned(),
                age: timeline.newest().map(|newest| (now - newest).num_seconds()),
                expected_interval: interval.map(|interval| interval.num_seconds()),
                expected_delay: delays.get(id).copied(),
                alerting: true,
            }
        })
        .chain(radar_site_ages(state, now))
        .collect()
}

/// The PVOL part of [`collection_data_ages`] (#193): each radar site
/// collection `{base}-{nod}` the last load registered, its Ready health
/// entry, aged from its newest volume at `now`, with no age once its
/// volumes have all left the catalog. The base id is the network's site
/// inventory and has none. A NOD is ASCII alphanumeric, so `{base}-` with no
/// further `-` belongs to this source and no other site. A configured id is
/// never a site, whose id is derived: so another source's base id
/// (`pvol-fi` beside `pvol`) is not read as a site `fi` of the first.
///
/// Not alerting, and so not a [`crate::delivery_delay::DataTimeline`]
/// either: a radar another service runs and takes down for maintenance is
/// not this server's to fix. Hence no delivery delay, and `odim-volume`
/// takes no `expected_interval`.
fn radar_site_ages(state: &ServerState, now: chrono::DateTime<chrono::Utc>) -> Vec<DataAge> {
    let configured: HashSet<String> = state
        .last_collections
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .keys()
        .cloned()
        .collect();
    let registered: Vec<String> = state
        .health
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter(|h| h.engine_type == "odim-volume" && h.status == CollectionStatus::Ready)
        .filter(|h| !configured.contains(&h.id))
        .map(|h| h.id.clone())
        .collect();
    let mut ages = Vec::new();
    for e in state
        .odim_volume_engines
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
    {
        let base = e.collection_id();
        let sites = e.site_timelines();
        for id in &registered {
            let Some(nod) = id
                .strip_prefix(base)
                .and_then(|rest| rest.strip_prefix('-'))
                .filter(|nod| !nod.is_empty() && nod.chars().all(|c| c.is_ascii_alphanumeric()))
            else {
                continue;
            };
            let (newest, interval) = match sites.get(nod) {
                Some(&(newest, interval)) => (Some(newest), interval),
                None => (None, None),
            };
            ages.push(DataAge {
                id: id.clone(),
                age: newest.map(|newest| (now - newest).num_seconds()),
                expected_interval: interval.map(|interval| interval.num_seconds()),
                expected_delay: None,
                alerting: false,
            });
        }
    }
    ages
}

/// Each engine type that reports a data age, as [`collection_data_ages`]
/// and the delivery delay read it: the timestamp its age is measured from
/// (listed at [`collection_data_ages`]) and the spacing of that timeline.
macro_rules! data_timeline {
    ($($engine:ty => $newest:ident),* $(,)?) => {$(
        impl crate::delivery_delay::DataTimeline for $engine {
            fn id(&self) -> &str {
                self.collection_id()
            }
            fn newest(&self) -> Option<chrono::DateTime<chrono::Utc>> {
                self.$newest()
            }
            fn interval(&self) -> Option<chrono::Duration> {
                self.expected_interval()
            }
        }
    )*};
}

data_timeline!(
    engine_geotiff::GeoTiffEngine => newest_time,
    engine_querydata::QueryDataEngine => newest_time,
    engine_bufr::BufrEngine => latest_report,
    engine_satellite::SatelliteEngine => newest_time,
    engine_netcdf::NetcdfEngine => newest_time,
    engine_nowcast::NowcastEngine => newest_time,
);

/// Every collection whose engine reports a data age
/// (`ds_core::config::DATA_AGE_ENGINES`), in this order, its engine `Arc`
/// cloned out of the registry lists, each lock released at once.
fn data_timelines(state: &ServerState) -> Vec<Arc<dyn crate::delivery_delay::DataTimeline>> {
    let mut timelines: Vec<Arc<dyn crate::delivery_delay::DataTimeline>> = Vec::new();
    macro_rules! extend {
        ($($field:ident),* $(,)?) => {$(
            timelines.extend(
                state
                    .$field
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .iter()
                    .map(|e| e.clone() as Arc<dyn crate::delivery_delay::DataTimeline>),
            );
        )*};
    }
    extend!(
        geotiff_engines,
        querydata_engines,
        bufr_engines,
        satellite_engines,
        netcdf_engines,
        nowcast_engines,
    );
    timelines
}

/// Time each collection's arrivals for `collection_expected_delay_seconds`
/// (#1389): [`observe_delivery`] every [`crate::delivery_delay::TICK`] on
/// the poll runtime, from boot until the server shuts down. The first
/// observation is every collection's baseline.
pub(crate) async fn delivery_delay_loop(state: AdminState) {
    let mut ticker = state
        .recovery_shutdown
        .ticker(crate::delivery_delay::TICK, ds_poll::FirstTick::Immediate);
    while ticker.tick().await {
        observe_delivery(&state);
    }
}

/// One observation of the delay tracker over the live registry: snapshot
/// reads, no I/O.
pub(crate) fn observe_delivery(state: &ServerState) {
    state
        .delivery_delays
        .observe(chrono::Utc::now(), &data_timelines(state));
}

/// One collection of [`collection_data_ages`], in whole seconds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DataAge {
    pub id: String,
    /// Now minus the newest data; `None` while the collection holds none.
    pub age: Option<i64>,
    /// The spacing its data is expected at; `None` without
    /// `expected_interval` and below two timesteps.
    pub expected_interval: Option<i64>,
    /// How late its data arrives (#1389); `None` until an arrival was
    /// observed.
    pub expected_delay: Option<i64>,
    /// Whether the freshness alerts watch it. `false` for a radar site
    /// (#193), whose series carry `alerting="false"` ([`DATA_AGE_UNALERTED`])
    /// and which has no delay.
    pub alerting: bool,
}

/// Set `collection_data_age_seconds`, `collection_has_data`,
/// `collection_expected_interval_seconds` and
/// `collection_expected_delay_seconds` from [`collection_data_ages`], the
/// `/health` source. A collection holding no data has `collection_has_data`
/// 0 and no age series (#1055), one without an expected interval no
/// interval series (#1375), one without an observed arrival no delay series
/// (#1389); a collection a reload removed has none. Only
/// those series are removed, never the whole family, so a concurrent scrape
/// cannot gather it half filled. A collection the alerts leave out has its
/// series in [`DATA_AGE_UNALERTED`] instead (#193). Every `/metrics` scrape
/// calls this; returns what it set.
pub(crate) fn refresh_data_age_gauge(state: &ServerState) -> Vec<DataAge> {
    // Read the ages under the lock: two scrapes racing a reload must not let
    // the older read set a removed collection's series again after the newer
    // one dropped it.
    let mut reported = DATA_AGE_REPORTED.lock().unwrap_or_else(|e| e.into_inner());
    refresh_data_age_gauge_locked(state, &mut reported)
}

/// The collections with an age series, with a `collection_has_data` series,
/// with an expected interval series and with an expected delay series, as
/// the last [`refresh_data_age_gauge`] set them, each with whether the
/// alerts watch it: the family its series is in. Its lock serializes the
/// refreshes.
static DATA_AGE_REPORTED: Mutex<[std::collections::BTreeSet<(String, bool)>; 4]> = Mutex::new([
    std::collections::BTreeSet::new(),
    std::collections::BTreeSet::new(),
    std::collections::BTreeSet::new(),
    std::collections::BTreeSet::new(),
]);

/// [`refresh_data_age_gauge`] under its lock, `reported` the guarded sets.
fn refresh_data_age_gauge_locked(
    state: &ServerState,
    reported: &mut [std::collections::BTreeSet<(String, bool)>; 4],
) -> Vec<DataAge> {
    use std::collections::BTreeSet;
    let ages = collection_data_ages(state);
    let ids = |keep: fn(&DataAge) -> bool| -> BTreeSet<(String, bool)> {
        ages.iter()
            .filter(|a| keep(a))
            .map(|a| (a.id.clone(), a.alerting))
            .collect()
    };
    let now = [
        ids(|a| a.age.is_some()),
        ids(|_| true),
        ids(|a| a.expected_interval.is_some()),
        ids(|a| a.expected_delay.is_some()),
    ];
    let families = [
        &*COLLECTION_DATA_AGE_SECONDS,
        &*COLLECTION_HAS_DATA,
        &*COLLECTION_EXPECTED_INTERVAL_SECONDS,
        &*COLLECTION_EXPECTED_DELAY_SECONDS,
    ];
    let unalerted = &*DATA_AGE_UNALERTED;
    // The series of `id` in family `i`, in the family the alerts watch or
    // the one they leave out, which has no delay family: a collection the
    // alerts leave out has no delay.
    let series = |i: usize, id: &str, alerting: bool| match alerting {
        true => Some(families[i].with_label_values(&[id])),
        false => unalerted
            .get(i)
            .map(|f| f.with_label_values(&[id, "false"])),
    };
    for (i, (before, after)) in reported.iter().zip(&now).enumerate() {
        for (gone, alerting) in before.difference(after) {
            // Err = no such series.
            let _ = match alerting {
                true => families[i].remove_label_values(&[gone.as_str()]),
                false => match unalerted.get(i) {
                    Some(family) => family.remove_label_values(&[gone.as_str(), "false"]),
                    None => Ok(()),
                },
            };
        }
    }
    for a in &ages {
        let values = [
            a.age,
            Some(i64::from(a.age.is_some())),
            a.expected_interval,
            a.expected_delay,
        ];
        for (i, value) in values.into_iter().enumerate() {
            // A series only for a value: no age without data, and so on.
            let Some(value) = value else { continue };
            if let Some(series) = series(i, &a.id, a.alerting) {
                series.set(value);
            }
        }
    }
    *reported = now;
    ages
}

/// `GET /health` parameters. Others are ignored, as they always were.
#[derive(Debug, Default, serde::Deserialize)]
pub struct HealthQuery {
    /// `loaded` (`loaded=true`), the readiness check (#317): answer 503
    /// while collections are still loading, until the startup load's
    /// readiness grace (`[server] startup_readiness_grace_secs`) has passed
    /// with some collection ready or degraded. `loaded=false` is the plain
    /// check.
    loaded: Option<String>,
}

/// GET /health — per-collection health status with data staleness info.
///
/// 200 while collections load (#317), so a container health check passes
/// from the first request; 503 once every collection failed. With `loaded`,
/// also 503 while collections load within the readiness grace, the body's
/// `loaded` saying why it answers as it does.
pub async fn health_handler(
    State(state): State<AdminState>,
    api_common::JsonQuery(query): api_common::JsonQuery<HealthQuery>,
) -> axum::response::Response {
    let wait_for_load = match query.loaded.as_deref() {
        None | Some("false") => false,
        Some("" | "true") => true,
        Some(other) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": format!("loaded must be true or false, not '{other}'")
                })),
            )
                .into_response();
        }
    };
    let health = effective_health(&state);

    // Build per-collection metadata from concrete engine types.
    // Uses EDR-style temporal extent format: { interval, values? }
    // `data_age_secs` comes from the source the `/metrics` gauge reads;
    // `poll_age_secs` is the time since the last poll that found data, for
    // the engines that track it (GeoTIFF, QueryData; #1007).
    let data_ages: HashMap<String, i64> = collection_data_ages(&state)
        .into_iter()
        .filter_map(|a| Some((a.id, a.age?)))
        .collect();
    let mut poll_ages: HashMap<String, i64> = HashMap::new();
    let mut temporal_info: HashMap<String, serde_json::Value> = HashMap::new();

    // Helper: build temporal extent { interval, values? } from a sorted
    // (first..last) timestamp list.
    fn temporal_from_times(times: &[chrono::DateTime<chrono::Utc>]) -> Option<serde_json::Value> {
        let first = times.first()?;
        let last = times.last()?;
        let mut obj = serde_json::Map::new();
        obj.insert(
            "interval".to_string(),
            json!([[first.to_rfc3339(), last.to_rfc3339()]]),
        );
        let values: Vec<String> = times.iter().map(|t| t.to_rfc3339()).collect();
        obj.insert("values".to_string(), json!(values));
        Some(json!(obj))
    }

    // Helper: build temporal extent from any EdrEngine
    fn build_temporal(engine: &dyn ds_core::edr_engine::EdrEngine) -> Option<serde_json::Value> {
        let (start, end) = engine.get_temporal_extent()?;
        let mut obj = serde_json::Map::new();
        obj.insert(
            "interval".to_string(),
            json!([[start.to_rfc3339(), end.to_rfc3339()]]),
        );
        if let Some(times) = engine.get_available_times() {
            let values: Vec<String> = times.iter().map(|t| t.to_rfc3339()).collect();
            obj.insert("values".to_string(), json!(values));
        }
        Some(json!(obj))
    }

    {
        let engines = state
            .geotiff_engines
            .read()
            .unwrap_or_else(|e| e.into_inner());
        for engine in engines.iter() {
            let id = engine.collection_id().to_string();
            if let Some(age) = engine.poll_age() {
                poll_ages.insert(id.clone(), age.num_seconds());
            }
            if let Some(temporal) = build_temporal(engine.as_ref()) {
                temporal_info.insert(id, temporal);
            }
        }
    }
    {
        let engines = state
            .querydata_engines
            .read()
            .unwrap_or_else(|e| e.into_inner());
        for engine in engines.iter() {
            let id = engine.collection_id().to_string();
            if let Some(age) = engine.poll_age() {
                poll_ages.insert(id.clone(), age.num_seconds());
            }
            if let Some(temporal) = build_temporal(engine.as_ref()) {
                temporal_info.insert(id, temporal);
            }
        }
    }
    {
        // BUFR: temporal extent from the store.
        let engines = state.bufr_engines.read().unwrap_or_else(|e| e.into_inner());
        for engine in engines.iter() {
            let id = engine.collection_id().to_string();
            if let Some(temporal) = build_temporal(engine.as_ref()) {
                temporal_info.insert(id, temporal);
            }
        }
    }
    {
        let engines = state.grib_engines.read().unwrap_or_else(|e| e.into_inner());
        for engine in engines.iter() {
            let views = engine.level_collections();
            if !views.is_empty() {
                for view in views {
                    if let Some(temporal) = build_temporal(&view) {
                        temporal_info.insert(view.collection_id().to_owned(), temporal);
                    }
                }
                continue;
            }
            let id = engine.collection_id().to_string();
            if let Some(temporal) = build_temporal(engine.as_ref()) {
                temporal_info.insert(id, temporal);
            }
        }
    }
    {
        let engines = state.zarr_engines.read().unwrap_or_else(|e| e.into_inner());
        for engine in engines.iter() {
            let id = engine.collection_id().to_string();
            if let Some(temporal) = build_temporal(engine.as_ref()) {
                temporal_info.insert(id, temporal);
            }
        }
    }
    {
        let engines = state
            .satellite_engines
            .read()
            .unwrap_or_else(|e| e.into_inner());
        for engine in engines.iter() {
            let id = engine.collection_id().to_string();
            if let Some(temporal) = temporal_from_times(&engine.times()) {
                temporal_info.insert(id, temporal);
            }
        }
    }
    {
        let engines = state
            .netcdf_engines
            .read()
            .unwrap_or_else(|e| e.into_inner());
        for engine in engines.iter() {
            let id = engine.collection_id().to_string();
            if let Some(temporal) = temporal_from_times(&engine.times()) {
                temporal_info.insert(id, temporal);
            }
        }
    }
    {
        // PVOL sources expand into one per-site collection each
        // (`{base}-{nod}`); the engine is keyed by `{base}` and does not
        // implement `EdrEngine`. `site_times()` returns every site's
        // timestamps from one catalog snapshot, so the temporal extents are
        // built without allocating a view per site (O(1)-from-a-snapshot per
        // request). Key each by the `{base}-{nod}` id to match the health
        // entries.
        let engines = state
            .odim_volume_engines
            .read()
            .unwrap_or_else(|e| e.into_inner());
        for engine in engines.iter() {
            for (nod, times) in engine.site_times() {
                if let Some(temporal) = temporal_from_times(&times) {
                    temporal_info.insert(format!("{}-{}", engine.collection_id(), nod), temporal);
                }
            }
        }
    }

    {
        // Nowcast engines (the Ready flip is in `effective_health`).
        let engines = state
            .nowcast_engines
            .read()
            .unwrap_or_else(|e| e.into_inner());
        for engine in engines.iter() {
            let id = engine.collection_id().to_string();
            let times = ds_core::map_engine::MapEngine::raster_info(engine.as_ref()).times;
            if let Some(temporal) = temporal_from_times(&times) {
                temporal_info.insert(id, temporal);
            }
        }
    }

    {
        // Period products (#1379): the windows' served end.
        let engines = state
            .period_engines
            .read()
            .unwrap_or_else(|e| e.into_inner());
        for engine in engines.iter() {
            let id = engine.collection_id().to_string();
            let times = ds_core::map_engine::MapEngine::raster_info(engine.as_ref()).times;
            if let Some(temporal) = temporal_from_times(&times) {
                temporal_info.insert(id, temporal);
            }
        }
    }

    // Enrich health entries with staleness and temporal extent
    let collections: Vec<serde_json::Value> = health
        .iter()
        .map(|h| {
            let mut entry = serde_json::to_value(h).unwrap_or_default();
            // The endpoint is public: the load error stays in the log.
            if let (CollectionStatus::Failed, Some(error)) = (h.status, &h.error) {
                entry["error"] = json!(load_error_class(error));
            }
            if let Some(age_secs) = data_ages.get(&h.id) {
                entry["data_age_secs"] = json!(*age_secs);
            }
            if let Some(age_secs) = poll_ages.get(&h.id) {
                entry["poll_age_secs"] = json!(*age_secs);
            }
            if let Some(temporal) = temporal_info.get(&h.id) {
                entry["extent"] = json!({ "temporal": temporal });
            }
            entry
        })
        .collect();

    let all_failed =
        !health.is_empty() && health.iter().all(|h| h.status == CollectionStatus::Failed);
    let loading = health.iter().any(|h| h.status == CollectionStatus::Loading);

    let overall = if loading {
        // The startup load has not built every collection yet (#317).
        "loading"
    } else if health.iter().all(|h| h.status == CollectionStatus::Ready) {
        "healthy"
    } else if all_failed {
        // Every collection failed — nothing to serve
        "unhealthy"
    } else {
        // Mix of ready/degraded/failed — server is functional but not fully healthy
        "degraded"
    };

    // Only return 503 when the server can't serve anything at all, or
    // when asked to wait for the startup load.
    let still_loading = health
        .iter()
        .filter(|h| h.status == CollectionStatus::Loading)
        .count();
    // The grace counts once some collection is served: a pod whose first
    // loads are all slow serves only 404s, and must not take traffic.
    let serving = health.iter().any(|h| {
        matches!(
            h.status,
            CollectionStatus::Ready | CollectionStatus::Degraded
        )
    });
    let grace_elapsed = state.startup.grace_elapsed();
    let ready_by_grace = grace_elapsed && serving;
    let status_code = if all_failed || (wait_for_load && loading && !ready_by_grace) {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::OK
    };

    let mut body = json!({
        "status": overall,
        "collections": collections
    });
    if wait_for_load {
        body["loaded"] = json!(match (loading, grace_elapsed, serving) {
            (false, ..) => "settled".to_string(),
            (true, true, true) => format!("grace elapsed, {still_loading} still loading"),
            (true, _, false) => format!("{still_loading} loading, none ready"),
            (true, false, true) => format!("{still_loading} still loading"),
        });
    }
    (status_code, Json(body)).into_response()
}

/// How long an encoded `/metrics` body answers further scrapes.
const METRICS_BODY_AGE: std::time::Duration = std::time::Duration::from_secs(1);

/// The last encoded `/metrics` body and when it was built. Its lock is held
/// while a body is built, so concurrent scrapes build one (#1610).
pub type MetricsBody = Arc<tokio::sync::Mutex<Option<(std::time::Instant, axum::body::Bytes)>>>;

/// GET /metrics — Prometheus text format.
///
/// The refresh and the encoding run on the blocking pool, one at a time;
/// scrapes that waited for them, or that come within [`METRICS_BODY_AGE`],
/// get the same body (#1610).
pub async fn metrics_handler(State(state): State<AdminState>) -> axum::response::Response {
    let mut last = state.metrics_body.clone().lock_owned().await;
    let body = match &*last {
        Some((built, body)) if built.elapsed() < METRICS_BODY_AGE => body.clone(),
        _ => {
            // The task owns the lock: a scraper that disconnects leaves the
            // build running, and the next one waits for its body.
            let build = tokio::task::spawn_blocking(move || {
                let body = axum::body::Bytes::from(encode_metrics(&state));
                *last = Some((std::time::Instant::now(), body.clone()));
                body
            });
            match build.await {
                Ok(body) => body,
                Err(e) => {
                    tracing::error!("/metrics task failed: {e}");
                    return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                }
            }
        }
    };
    (
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        body,
    )
        .into_response()
}

/// Every `/metrics` family, brought up to date from engine and cache state
/// and encoded. Takes the admission budgets' high-water marks, so each body
/// built holds the peaks since the one before it: a body served again loses
/// none.
pub(crate) fn encode_metrics(state: &AdminState) -> Vec<u8> {
    refresh_metrics(state);
    LazyLock::force(&ADMIN_AUTH_FAILURES);
    update_budget_peaks();
    let encoder = TextEncoder::new();
    let metric_families = REGISTRY.gather();
    let mut buffer = Vec::new();
    encoder.encode(&metric_families, &mut buffer).unwrap();
    buffer
}

/// Bring every `/metrics` family up to date from engine and cache state,
/// returning the process memory read. Reading a process-wide cache's or
/// budget's figures builds it, which enters it in the memory plan: the
/// plan's log and endpoint call this first, so they list what `/metrics`
/// reports (#1306).
pub(crate) fn refresh_metrics(state: &AdminState) -> MemoryReading {
    // First, before any metrics lock.
    refresh_health_gauges(state);
    refresh_data_age_gauge(state);

    // Read from current WMS state (survives reloads via ArcSwap)
    let wms = state.wms.load();
    RENDER_SEMAPHORE_AVAILABLE.set(wms.render_semaphore.available_permits() as i64);
    let execution = ds_executor::metrics();
    RENDER_QUEUE_DEPTH.set(execution.queued as i64);
    RENDER_QUEUE_CAPACITY.set(execution.capacity as i64);
    RENDER_QUEUE_REJECTED.feed(execution.rejected);
    let volumes = ds_executor::volume_queue_metrics();
    TILES3D_QUEUE_DEPTH.set(volumes.queued as i64);
    TILES3D_QUEUE_CAPACITY.set(volumes.capacity as i64);
    TILES3D_QUEUE_REJECTED.feed(volumes.rejected);
    let [queue, render] = &*RENDER_DEADLINES;
    queue.feed(execution.timed_out_queue);
    render.feed(execution.timed_out_render);
    let memory = &*ds_executor::budget::RENDER_MEMORY;
    RENDER_MEMORY_AVAILABLE.set(memory.available().min(i64::MAX as u64) as i64);
    RENDER_MEMORY_TOTAL.set(memory.capacity().min(i64::MAX as u64) as i64);
    let reading = update_memory_gauges();
    PROCESS_START_TIME.set(*PROCESS_STARTED.get_or_init(unix_now));

    // Delta-tracked cache counters: cache implementations expose cumulative
    // (hits, misses) values but may be replaced on reload; each CacheMetricSet
    // converts them to monotonic Prometheus counters (rebaselining on a
    // backward step without emitting a spike). The per-collection labelled
    // families further below still use CACHE_COUNTER_STATE.
    let mut counter_state = CACHE_COUNTER_STATE
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let [oversize, deadline] = &*RENDER_MEMORY_REJECTED;
    oversize.feed(memory.rejected_oversize());
    deadline.feed(memory.rejected_deadline());
    let (used, limit, rejected) = api_edr::response_budget_metrics();
    EDR_RESPONSE_USED.set(used.min(i64::MAX as u64) as i64);
    EDR_RESPONSE_LIMIT.set(limit.min(i64::MAX as u64) as i64);
    EDR_RESPONSE_REJECTED.feed(rejected);
    let (used, limit, rejected) = api_features::response_budget::metrics();
    FEATURES_RESPONSE_USED.set(used.min(i64::MAX as u64) as i64);
    FEATURES_RESPONSE_LIMIT.set(limit.min(i64::MAX as u64) as i64);
    FEATURES_RESPONSE_REJECTED.feed(rejected);

    // Rendered image cache: global (single cache shared across collections).
    RENDERED_CACHE_METRICS.update(
        wms.rendered_cache.metrics(),
        Some(wms.rendered_cache.len() as u64),
    );

    // Meta-tile pixel cache: global, same delta-tracking as the rendered cache.
    METATILE_CACHE_METRICS.update(wms.tile_cache.metrics(), Some(wms.tile_cache.len() as u64));
    METATILE_DECLINES.feed(ds_render::metatile::budget_declines_total());
    // MVT tile cache and solid-image memo (#1307): process-wide, kept or
    // rebuilt with the render caches.
    let tiles = state.tiles.load();
    let vector = &tiles.vector_tile_cache;
    VECTOR_TILE_CACHE_METRICS.update(vector.metrics(), Some(vector.len() as u64));
    let (solid, solid_entries) = ds_render::solid_image_cache_metrics();
    SOLID_IMAGE_CACHE_METRICS.update(solid, Some(solid_entries));

    // PVOL lazy pixel cache: process-global (never replaced on reload). Only
    // emit when PVOL collections are loaded, so non-radar deployments don't
    // carry empty `pvol_*` series. Recover from a poisoned lock
    // (`into_inner`) — a panic elsewhere must not silently suppress the
    // failure metric.
    let has_pvol = !state
        .odim_volume_engines
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .is_empty();
    if has_pvol {
        let pixel = engine_odim::pixel_cache_metrics();
        PVOL_PIXEL_CACHE_METRICS.update(pixel.cache, Some(pixel.entries));
        PVOL_PIXEL_CACHE_INSERTS.feed(pixel.inserts);
        PVOL_PIXEL_READ_FAILURES.feed(pixel.read_failures);
        for (counter, aborts) in PVOL_PIXEL_READ_ABORTS.iter().zip(pixel.read_aborts) {
            counter.feed(aborts);
        }
        let (used, limit, rejected) = engine_odim::read_budget::metrics();
        PVOL_READ_USED.set(used.min(i64::MAX as u64) as i64);
        PVOL_READ_LIMIT.set(limit.min(i64::MAX as u64) as i64);
        PVOL_READ_REJECTED.feed(rejected);

        // Voxel-grid + storm-cell set caches: same process-global shape.
        PVOL_VOXEL_GRID_CACHE_METRICS.update(engine_odim::voxel_grid_cache_metrics(), None);
        PVOL_CELL_SET_CACHE_METRICS.update(engine_odim::cell_set_cache_metrics(), None);
        for engine in state
            .odim_volume_engines
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
        {
            let collection = engine.collection_id();
            PVOL_CATALOG_BYTES
                .with_label_values(&[collection])
                .set(engine.catalog_bytes().min(i64::MAX as u64) as i64);
            // Scans (#193): every series touched, so each exists from boot.
            let scans = engine.scan_metrics();
            let [ok, failed, cached, parsed, read_failed, parse_failed] = delta_counts(
                &mut counter_state.pvol_scans,
                collection,
                [
                    scans.scans_ok,
                    scans.scans_failed,
                    scans.cached,
                    scans.parsed,
                    scans.read_failures,
                    scans.parse_failures,
                ],
            );
            for (result, delta) in [("ok", ok), ("failed", failed)] {
                PVOL_SCANS
                    .with_label_values(&[collection, result])
                    .inc_by(delta);
            }
            for (outcome, delta) in [
                ("cached", cached),
                ("parsed", parsed),
                ("read_failed", read_failed),
                ("parse_failed", parse_failed),
            ] {
                PVOL_SCAN_VOLUMES
                    .with_label_values(&[collection, outcome])
                    .inc_by(delta);
            }
            PVOL_LAST_SCAN_SECONDS
                .with_label_values(&[collection])
                .set(scans.last_scan.as_secs_f64());
            PVOL_CATALOG_VOLUMES
                .with_label_values(&[collection])
                .set(scans.volumes.min(i64::MAX as u64) as i64);
            PVOL_CATALOG_SITES
                .with_label_values(&[collection])
                .set(scans.sites.min(i64::MAX as u64) as i64);
            PVOL_SITES_OVER_CAP
                .with_label_values(&[collection])
                .set(scans.sites_over_cap.min(i64::MAX as u64) as i64);
            feed_storage_bytes(collection, "odim-volume", engine.storage_bytes_read());
        }
    }

    // COMP composite cache: same process-global shape as the PVOL caches.
    // Only emit when COMP (`engine_type = "odim"`) collections are loaded, so
    // non-radar / PVOL-only deployments don't carry empty `odim_composite_*`
    // series.
    let has_comp = !state
        .odim_engines
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .is_empty();
    if has_comp {
        ODIM_COMPOSITE_CACHE_METRICS.update(engine_odim::composite_cache_metrics(), None);
        for engine in state
            .odim_engines
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
        {
            feed_storage_bytes(engine.collection_id(), "odim", engine.storage_bytes_read());
        }
    }

    // 3D Tiles encoded-content cache: process-global, like the PVOL caches.
    // Only emit when 3D Tiles collections are loaded, so other deployments
    // don't carry empty `tiles3d_*` series.
    if !state.tiles_3d.load().volume_engines.is_empty() {
        TILES3D_CONTENT_CACHE_METRICS.update(api_3dtiles::content_cache_metrics(), None);
    }

    // GeoTIFF decoded-chunk cache (#463): process-global, like the ODIM
    // caches. Only emit when geotiff collections are loaded, so other
    // deployments don't carry empty `geotiff_decoded_chunk_*` series.
    let has_geotiff = !state
        .geotiff_engines
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .is_empty();
    if has_geotiff {
        let (used, limit, rejected) = engine_geotiff::decode_budget::metrics();
        GEOTIFF_DECODE_USED.set(used.min(i64::MAX as u64) as i64);
        GEOTIFF_DECODE_LIMIT.set(limit.min(i64::MAX as u64) as i64);
        GEOTIFF_DECODE_REJECTED.feed(rejected);
        GEOTIFF_DECODED_CHUNK_CACHE_METRICS
            .update(engine_geotiff::decoded_chunk_cache_metrics(), None);
    }
    let has_netcdf = !state
        .netcdf_engines
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .is_empty();
    if has_netcdf {
        let (used, limit, rejected) = engine_netcdf::decode_budget::metrics();
        NETCDF_READ_USED.set(used.min(i64::MAX as u64) as i64);
        NETCDF_READ_LIMIT.set(limit.min(i64::MAX as u64) as i64);
        NETCDF_READ_REJECTED.feed(rejected);
        NETCDF_FIELD_CACHE_METRICS.update(engine_netcdf::field_cache_metrics(), None);
        NETCDF_BLOCK_CACHE_METRICS.update(engine_netcdf::block_cache_metrics(), None);
        NETCDF_CHUNK_CACHE_METRICS.update(engine_netcdf::chunk_cache_metrics(), None);
        let (pending, detached, inline) = engine_netcdf::detached_fill_metrics();
        NETCDF_DETACHED_PENDING.set(pending.min(i64::MAX as usize) as i64);
        NETCDF_DETACHED_TOTAL.feed(detached);
        NETCDF_DETACHED_INLINE.feed(inline);
        for engine in state
            .netcdf_engines
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
        {
            NETCDF_OPEN_FILE_BYTES
                .with_label_values(&[engine.collection_id()])
                .set(engine.open_file_bytes().min(i64::MAX as u64) as i64);
        }
    }
    // Hosts behind `ds_storage::build_http_store_limited`, today the remote
    // NetCDF sources, and every S3 bucket a store is built on (#1530),
    // labelled `host[:port]/bucket`. A bucket a reload left without a store
    // is no longer reported: its series go.
    let hosts = ds_storage::host_requests();
    let reported: HashSet<&str> = hosts.iter().map(|host| host.host.as_str()).collect();
    counter_state.storage_host_throttled.retain(|host, _| {
        let kept = reported.contains(host.as_str());
        if !kept {
            for gauge in [
                &*STORAGE_HOST_REQUESTS_IN_FLIGHT,
                &*STORAGE_HOST_REQUESTS_QUEUED,
                &*STORAGE_HOST_REQUEST_LIMIT,
            ] {
                let _ = gauge.remove_label_values(&[host]);
            }
            let _ = STORAGE_HOST_THROTTLED_TOTAL.remove_label_values(&[host]);
        }
        kept
    });
    for host in &hosts {
        let label = [host.host.as_str()];
        STORAGE_HOST_REQUESTS_IN_FLIGHT
            .with_label_values(&label)
            .set(host.in_flight.min(i64::MAX as usize) as i64);
        STORAGE_HOST_REQUESTS_QUEUED
            .with_label_values(&label)
            .set(host.queued.min(i64::MAX as usize) as i64);
        STORAGE_HOST_REQUEST_LIMIT
            .with_label_values(&label)
            .set(host.limit.min(i64::MAX as usize) as i64);
        let [throttled] = delta_counts(
            &mut counter_state.storage_host_throttled,
            &host.host,
            [host.throttled],
        );
        STORAGE_HOST_THROTTLED_TOTAL
            .with_label_values(&label)
            .inc_by(throttled);
    }
    // Every remote store's retryable answers (#1336), S3 and HTTP, the
    // operations a fallback source served (#1560) and the listings refused
    // for their size (#1613). Only the accepted config's collections, and
    // the stores no engine named: a request a removed collection still had
    // in flight cannot bring its pruned series back. Each series follows its
    // cumulative count, which only a reload removing its collection resets,
    // together with the series and under this lock
    // (`prune_collection_series`).
    let live = state
        .last_collections
        .read()
        .unwrap_or_else(|e| e.into_inner());
    for answers in ds_storage::retryable_responses() {
        let collection = answers.collection.as_deref();
        if collection.is_some_and(|id| !live.contains_key(id)) {
            continue;
        }
        let status = answers.status.to_string();
        let series = STORAGE_RETRYABLE_RESPONSES.with_label_values(&[
            collection.unwrap_or_default(),
            &answers.host,
            &status,
        ]);
        series.inc_by(answers.count.saturating_sub(series.get()));
    }
    for failovers in ds_storage::failovers() {
        let collection = failovers.collection.as_deref();
        if collection.is_some_and(|id| !live.contains_key(id)) {
            continue;
        }
        let series = STORAGE_FAILOVERS.with_label_values(&[
            collection.unwrap_or_default(),
            &failovers.store,
            &failovers.fallback,
            failovers.reason,
        ]);
        series.inc_by(failovers.count.saturating_sub(series.get()));
    }
    for refused in ds_storage::refused_listings() {
        let collection = refused.collection.as_deref();
        if collection.is_some_and(|id| !live.contains_key(id)) {
            continue;
        }
        let series = STORAGE_LISTINGS_REFUSED.with_label_values(&[
            collection.unwrap_or_default(),
            &refused.store,
            refused.limit,
        ]);
        series.inc_by(refused.count.saturating_sub(series.get()));
    }
    drop(live);
    let satellite_engines = state
        .satellite_engines
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    SATELLITE_FRAME_WINDOW_BYTES.reset();
    SATELLITE_FRAME_WINDOW_RESIDENT_BYTES.reset();
    if !satellite_engines.is_empty() {
        SATELLITE_FRAME_CACHE_METRICS.update(engine_satellite::frame_metrics(), None);
        SATELLITE_STRIP_CACHE_METRICS.update(engine_satellite::strip_metrics(), None);
        SATELLITE_FRAME_REINGESTS.feed(engine_satellite::frame_reingests());
        let (used, limit, rejected) = engine_satellite::read_budget::metrics();
        SATELLITE_READ_USED.set(used.min(i64::MAX as u64) as i64);
        SATELLITE_READ_LIMIT.set(limit.min(i64::MAX as u64) as i64);
        SATELLITE_READ_REJECTED.feed(rejected);
        for engine in &satellite_engines {
            let window = engine.frame_window();
            let collection = [engine.collection_id()];
            SATELLITE_FRAME_WINDOW_BYTES
                .with_label_values(&collection)
                .set(window.bytes.min(i64::MAX as u64) as i64);
            SATELLITE_FRAME_WINDOW_RESIDENT_BYTES
                .with_label_values(&collection)
                .set(window.resident_bytes.min(i64::MAX as u64) as i64);
        }
    }

    // Lightning strike-window cache (#504): only meaningful once a postgis
    // map layer has rendered, but the family is cheap either way.
    if !state
        .postgis_engines
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .is_empty()
    {
        LIGHTNING_STRIKE_CACHE_METRICS.update(engine_postgis::strike_window_cache_metrics(), None);
    }
    // The station-frame cache (#1063) is shared by every station engine's
    // symbol layers: CSV and BUFR as well as PostGIS (#1204).
    STATION_FRAME_CACHE_METRICS.update(
        ds_render::station_symbols::station_frame_cache_metrics(),
        None,
    );

    // Tile cache: per-collection, every collection's series from boot.
    if let Ok(engines) = state.geotiff_engines.read() {
        for engine in engines.iter() {
            let collection = engine.collection_id();
            let entries = engine.tile_cache_utilization().2;
            TILE_CACHE_METRICS.update(
                collection,
                engine.tile_cache_metrics(),
                Some(entries as u64),
                counter_state.tile.entry(collection.to_owned()).or_default(),
            );

            feed_storage_bytes(collection, "geotiff", engine.storage_bytes_read());
        }
    }

    if let Ok(engines) = state.zarr_engines.read() {
        if !engines.is_empty() {
            let (used, limit, rejected) = engine_zarr::read_budget::metrics();
            ZARR_READ_USED.set(used.min(i64::MAX as u64) as i64);
            ZARR_READ_LIMIT.set(limit.min(i64::MAX as u64) as i64);
            ZARR_READ_REJECTED.feed(rejected);
        }
        for engine in engines.iter() {
            let collection = engine.collection_id();
            ZARR_DECODED_CACHE_METRICS.update(
                collection,
                engine.decoded_cache_metrics(),
                None,
                counter_state
                    .zarr_decoded
                    .entry(collection.to_owned())
                    .or_default(),
            );
            // A plain store's; an Icechunk repository has none.
            if let Some(metrics) = engine.object_cache_metrics() {
                ZARR_OBJECT_CACHE_METRICS.update(
                    collection,
                    metrics,
                    None,
                    counter_state
                        .zarr_object
                        .entry(collection.to_owned())
                        .or_default(),
                );
            }
            // An Icechunk repository's; a plain store has neither.
            if let Some(metrics) = engine.icechunk_payload_cache_metrics() {
                ZARR_ICECHUNK_PAYLOAD_CACHE_METRICS.update(
                    collection,
                    metrics,
                    None,
                    counter_state
                        .zarr_icechunk_payload
                        .entry(collection.to_owned())
                        .or_default(),
                );
            }
            if let Some((requests, bytes)) = engine.icechunk_storage_counts() {
                let deltas = delta_counts(
                    &mut counter_state.zarr_icechunk_storage,
                    collection,
                    [requests, bytes],
                );
                for (family, delta) in [
                    &ZARR_ICECHUNK_STORAGE_REQUESTS,
                    &ZARR_ICECHUNK_STORAGE_READ_BYTES,
                ]
                .into_iter()
                .zip(deltas)
                {
                    // Always touched, so both series exist before a read.
                    family.with_label_values(&[collection]).inc_by(delta);
                }
            }
            // First: reading it drops ranges past their time, counted
            // unused in the read-ahead counts below.
            if let Some(staged) = engine.icechunk_staged_bytes() {
                ZARR_ICECHUNK_STAGED_BYTES
                    .with_label_values(&[collection])
                    .set(staged.min(i64::MAX as u64) as i64);
            }
            if let Some(ahead) = engine.icechunk_read_ahead() {
                let [used, unused, skipped, serial, failed, expired, stopped] = delta_counts(
                    &mut counter_state.zarr_icechunk_read_ahead,
                    collection,
                    [
                        ahead.used,
                        ahead.unused,
                        ahead.skipped,
                        ahead.serial,
                        ahead.failed,
                        ahead.expired,
                        ahead.preloads_stopped,
                    ],
                );
                for (outcome, delta) in [
                    ("used", used),
                    ("unused", unused),
                    ("skipped", skipped),
                    ("serial", serial),
                    ("failed", failed),
                    ("expired", expired),
                ] {
                    ZARR_ICECHUNK_PREFETCHED
                        .with_label_values(&[collection, outcome])
                        .inc_by(delta);
                }
                ZARR_ICECHUNK_PRELOADS_STOPPED
                    .with_label_values(&[collection])
                    .inc_by(stopped);
            }
        }
    }

    // GRIB grid cache: per-source (all its level collections share it).
    if let Ok(engines) = state.grib_engines.read() {
        for engine in engines.iter() {
            let collection = engine.collection_id();
            GRIB_MESSAGE_CACHE_METRICS.update(
                collection,
                engine.message_cache_metrics(),
                None,
                counter_state
                    .grib_message
                    .entry(collection.to_owned())
                    .or_default(),
            );
            GRIB_POINT_INDEX_CACHE_METRICS.update(
                collection,
                engine.point_index_cache_metrics(),
                None,
                counter_state
                    .grib_point_index
                    .entry(collection.to_owned())
                    .or_default(),
            );
            if let Some(snap) = engine.wis2_status() {
                scrape_wis2_status(&mut counter_state.wis2, collection, &snap);
            }
            GRIB_UNSTRUCTURED_GRID_BYTES
                .with_label_values(&[collection])
                .set(i64::try_from(engine.mesh_bytes()).unwrap_or(i64::MAX));
            let fields = engine.point_field_counts();
            let previous = counter_state
                .grib_point_fields
                .entry(collection.to_owned())
                .or_default();
            if fields.0 >= previous.0 && fields.1 >= previous.1 {
                for (path, delta) in [
                    ("partial", fields.0 - previous.0),
                    ("full", fields.1 - previous.1),
                ] {
                    // Always touched, so both series exist before traffic.
                    GRIB_POINT_FIELDS
                        .with_label_values(&[collection, path])
                        .inc_by(delta);
                }
            }
            *previous = fields;
            let fetches = engine.point_fetch_counts();
            let previous = counter_state
                .grib_point_fetches
                .entry(collection.to_owned())
                .or_default();
            let advanced = fetches.iter().zip(previous.iter()).all(
                |(&(_, gets, bytes), &(was_gets, was_bytes))| {
                    gets >= was_gets && bytes >= was_bytes
                },
            );
            if advanced {
                for (&(mode, gets, bytes), &(was_gets, was_bytes)) in
                    fetches.iter().zip(previous.iter())
                {
                    // Always touched, so every series exists before traffic.
                    GRIB_POINT_FETCHES
                        .with_label_values(&[collection, mode])
                        .inc_by(gets - was_gets);
                    GRIB_POINT_FETCH_BYTES
                        .with_label_values(&[collection, mode])
                        .inc_by(bytes - was_bytes);
                }
            }
            *previous = fetches.map(|(_, gets, bytes)| (gets, bytes));
            let (gets, bytes, hits) = engine.prewarm_counts();
            let deltas = delta_counts(
                &mut counter_state.grib_prewarm,
                collection,
                [gets, bytes, hits],
            );
            for (family, delta) in [&GRIB_PREWARM_GETS, &GRIB_PREWARM_BYTES, &GRIB_PREWARM_HITS]
                .into_iter()
                .zip(deltas)
            {
                // Always touched, so every series exists before a pre-warm.
                family.with_label_values(&[collection]).inc_by(delta);
            }
            let (gets, bytes, hits) = engine.read_ahead_counts();
            let deltas = delta_counts(
                &mut counter_state.grib_read_ahead,
                collection,
                [gets, bytes, hits],
            );
            for (family, delta) in [
                &GRIB_READ_AHEAD_GETS,
                &GRIB_READ_AHEAD_BYTES,
                &GRIB_READ_AHEAD_HITS,
            ]
            .into_iter()
            .zip(deltas)
            {
                // Always touched, so every series exists before a map read.
                family.with_label_values(&[collection]).inc_by(delta);
            }
            let entries = engine.grid_cache_utilization().2;
            GRID_CACHE_METRICS.update(
                collection,
                engine.grid_cache_metrics(),
                Some(entries as u64),
                counter_state.grid.entry(collection.to_owned()).or_default(),
            );

            feed_storage_bytes(collection, "grib", engine.storage_bytes_read());
        }
    }

    // PostGIS per-collection / per-pool metrics (#110). Gauges (up, pool stats,
    // last-refresh duration) are set live each scrape. The three cumulative
    // counts are real counters with rebaseline-on-reset delta-tracking: engines
    // are replaced on reload (their in-engine counts reset to 0), so a backward
    // step rebaselines the delta to keep the Prometheus counter monotonic — no
    // saw-tooth that would clamp `rate()`/`increase()` to 0. Multiple
    // collections can share a pool_key; they set the same pool gauge (idempotent).
    {
        let engines = state
            .postgis_engines
            .read()
            .unwrap_or_else(|e| e.into_inner());
        // Rebuilt every scrape so a collection removed on reload leaves no
        // stale `1` behind. The gather below runs after the counter-state
        // lock is released, so a scrape that overlaps another's reset can
        // briefly miss the series, like the satellite gauges.
        POSTGIS_LOCATIONS_TRUNCATED.reset();
        for engine in engines.iter() {
            let cid = engine.collection_id();
            POSTGIS_LOCATIONS_TRUNCATED
                .with_label_values(&[cid])
                .set(i64::from(engine.locations_truncated()));
            let snap = engine.health_snapshot();
            // Only emit postgis_up once the first ping has run — before that the
            // status is the optimistic seed, and emitting `1` would disagree with
            // `/health` (which keeps the boot snapshot until probed).
            if snap.probed {
                POSTGIS_UP.with_label_values(&[cid]).set(match snap.status {
                    engine_postgis::HealthStatus::Ready => 1,
                    engine_postgis::HealthStatus::Degraded => 0,
                });
            }
            POSTGIS_METADATA_REFRESH_SECONDS
                .with_label_values(&[cid])
                .set(snap.last_refresh_secs);

            let cur = (
                snap.refresh_total,
                snap.refresh_failures,
                snap.ping_total,
                snap.ping_failures,
            );
            let last = counter_state
                .postgis
                .get(cid)
                .copied()
                .unwrap_or((0, 0, 0, 0));
            // Rebaseline (treat last as 0) if any count went backward — the engine
            // was replaced on reload — so the delta is never negative.
            let base = if cur.0 < last.0 || cur.1 < last.1 || cur.2 < last.2 || cur.3 < last.3 {
                (0, 0, 0, 0)
            } else {
                last
            };
            POSTGIS_METADATA_REFRESHES_TOTAL
                .with_label_values(&[cid])
                .inc_by(cur.0 - base.0);
            POSTGIS_METADATA_REFRESH_FAILURES_TOTAL
                .with_label_values(&[cid])
                .inc_by(cur.1 - base.1);
            POSTGIS_PINGS_TOTAL
                .with_label_values(&[cid])
                .inc_by(cur.2 - base.2);
            POSTGIS_PING_FAILURES_TOTAL
                .with_label_values(&[cid])
                .inc_by(cur.3 - base.3);
            counter_state.postgis.insert(cid.to_string(), cur);

            let pk = engine.pool_key_label();
            let st = engine.pool().status();
            POSTGIS_POOL_SIZE
                .with_label_values(&[pk])
                .set(st.size as i64);
            POSTGIS_POOL_MAX_SIZE
                .with_label_values(&[pk])
                .set(st.max_size as i64);
            POSTGIS_POOL_AVAILABLE
                .with_label_values(&[pk])
                .set(st.available as i64);
            POSTGIS_POOL_WAITING
                .with_label_values(&[pk])
                .set(st.waiting as i64);
        }
    }

    // Nowcast: per-collection generation counters (delta pattern — engines
    // are replaced on reload, detected as a backward step) and gauges.
    if let Ok(engines) = state.nowcast_engines.read() {
        for engine in engines.iter() {
            let collection = engine.collection_id();
            let (generations, failures, last_ms, lag_secs, retained, frames) = engine.metrics();
            let entry = counter_state
                .nowcast
                .entry(collection.to_string())
                .or_insert((0, 0));
            // A backward step rebaselines; touched either way, so the
            // series exist from boot (#1307).
            let (dg, df) = if generations < entry.0 || failures < entry.1 {
                (0, 0)
            } else {
                (generations - entry.0, failures - entry.1)
            };
            *entry = (generations, failures);
            NOWCAST_GENERATIONS
                .with_label_values(&[collection])
                .inc_by(dg);
            NOWCAST_GENERATION_FAILURES
                .with_label_values(&[collection])
                .inc_by(df);
            NOWCAST_LAST_GENERATION_MS
                .with_label_values(&[collection])
                .set(last_ms as i64);
            NOWCAST_SOURCE_LAG_SECONDS
                .with_label_values(&[collection])
                .set(lag_secs as i64);
            NOWCAST_RETAINED_GENERATIONS
                .with_label_values(&[collection])
                .set(retained as i64);
            NOWCAST_FRAMES
                .with_label_values(&[collection])
                .set(frames as i64);
            NOWCAST_FRAME_BYTES
                .with_label_values(&[collection])
                .set(engine.frame_bytes().min(i64::MAX as u64) as i64);
            let tracks = engine.track_metrics();
            let t = counter_state
                .nowcast_tracks
                .entry(collection.to_string())
                .or_insert((0, 0, 0, 0, 0));
            let backward = tracks.0 < t.0
                || tracks.1 < t.1
                || tracks.2 < t.2
                || tracks.3 < t.3
                || tracks.4 < t.4;
            let since = |now: u64, was: u64| if backward { 0 } else { now - was };
            for (delta, counter) in [
                (since(tracks.0, t.0), &*NOWCAST_CELL_BIRTHS_TOTAL),
                (since(tracks.1, t.1), &*NOWCAST_CELL_DEATHS_TOTAL),
                (since(tracks.2, t.2), &*NOWCAST_CELL_PASS1_MATCHES_TOTAL),
                (since(tracks.3, t.3), &*NOWCAST_CELL_PASS2_MATCHES_TOTAL),
                (since(tracks.4, t.4), &*NOWCAST_CELL_VELOCITY_CLAMPS_TOTAL),
            ] {
                counter.with_label_values(&[collection]).inc_by(delta);
            }
            *t = tracks;
            if let Some((csi, persistence)) = engine.skill_permille() {
                NOWCAST_LEAD1_CSI
                    .with_label_values(&[collection])
                    .set(csi as i64);
                NOWCAST_LEAD1_PERSISTENCE_CSI
                    .with_label_values(&[collection])
                    .set(persistence as i64);
            }
            update_nowcast_lead_skill(collection, &engine.lead_skill(), &mut counter_state);
        }
    }

    // Station grids (#1082): per collection and parameter, rebuilt each
    // scrape so a removed collection's series go; the shared cache and
    // computation budget once.
    if let Ok(engines) = state.station_grid_engines.read() {
        STATION_GRID_STATIONS.reset();
        for engine in engines.iter() {
            let collection = engine.collection_id();
            for (parameter, stations) in engine.station_counts() {
                if let Some(stations) = stations {
                    STATION_GRID_STATIONS
                        .with_label_values(&[collection, &parameter])
                        .set(stations as i64);
                }
            }
            let (analyses, failures, last_ms) = engine.metrics();
            let d = delta_counts(
                &mut counter_state.station_grid,
                collection,
                [analyses, failures],
            );
            STATION_GRID_ANALYSES_TOTAL
                .with_label_values(&[collection])
                .inc_by(d[0]);
            STATION_GRID_FAILURES_TOTAL
                .with_label_values(&[collection])
                .inc_by(d[1]);
            STATION_GRID_LAST_ANALYSIS_MS
                .with_label_values(&[collection])
                .set(last_ms as i64);
        }
        update_station_grid_residual_gauges(&engines);
        if !engines.is_empty() {
            STATION_GRID_CACHE_METRICS.update(engine_station_grid::cache_metrics(), None);
            let (used, limit, rejected) = engine_station_grid::budget_metrics();
            STATION_GRID_COMPUTE_USED.set(used.min(i64::MAX as u64) as i64);
            STATION_GRID_COMPUTE_LIMIT.set(limit.min(i64::MAX as u64) as i64);
            STATION_GRID_COMPUTE_REJECTED.feed(rejected);
        }
    }

    // Period products (#1379): grid bytes, polls and frame reads.
    if let Ok(engines) = state.period_engines.read() {
        for engine in engines.iter() {
            let collection = engine.collection_id();
            let (polls, reads, _) = engine.metrics();
            let d = delta_counts(&mut counter_state.period, collection, [polls, reads]);
            PERIOD_POLLS_TOTAL
                .with_label_values(&[collection])
                .inc_by(d[0]);
            PERIOD_FRAME_READS_TOTAL
                .with_label_values(&[collection])
                .inc_by(d[1]);
            PERIOD_GRID_BYTES
                .with_label_values(&[collection])
                .set(engine.grid_bytes().min(i64::MAX as u64) as i64);
        }
    }

    // CAP engines: catalog gauges + supersede counter for every mode, and the
    // WIS2 pipeline / accumulator series for WIS2-mode collections.
    if let Ok(engines) = state.cap_engines.read() {
        for engine in engines.iter() {
            let cid = engine.collection_id();
            CAP_ALERTS_ACTIVE
                .with_label_values(&[cid])
                .set(engine.record_count() as i64);
            let memory = engine.memory();
            for (part, bytes) in [
                ("accumulator", memory.accumulator_bytes),
                ("catalog", Some(memory.catalog_bytes)),
                ("geocode", memory.geocode_bytes),
            ] {
                if let Some(bytes) = bytes {
                    CAP_ALERT_BYTES
                        .with_label_values(&[cid, part])
                        .set(bytes.min(i64::MAX as u64) as i64);
                }
            }
            let src = engine.wis2_source_stats().unwrap_or([0; 8]);
            let cur = [
                engine.superseded_total(),
                src[0],
                src[1],
                src[2],
                src[3],
                src[4],
                src[5],
                src[6],
            ];
            let d = delta_counts(&mut counter_state.cap, cid, cur);
            CAP_ALERTS_SUPERSEDED_TOTAL
                .with_label_values(&[cid])
                .inc_by(d[0]);
            if engine.is_wis2() {
                CAP_ALERTS_HELD.with_label_values(&[cid]).set(src[7] as i64);
                CAP_WIS2_DOCUMENTS_TOTAL
                    .with_label_values(&[cid, "ingested"])
                    .inc_by(d[1]);
                CAP_WIS2_DOCUMENTS_TOTAL
                    .with_label_values(&[cid, "rejected"])
                    .inc_by(d[2]);
                CAP_WIS2_DOCUMENTS_TOTAL
                    .with_label_values(&[cid, "deleted"])
                    .inc_by(d[3]);
                CAP_WIS2_GEOMETRY_HINTS_TOTAL
                    .with_label_values(&[cid, "attached"])
                    .inc_by(d[4]);
                CAP_WIS2_GEOMETRY_HINTS_TOTAL
                    .with_label_values(&[cid, "rejected"])
                    .inc_by(d[5]);
                CAP_WIS2_EVICTED_TOTAL
                    .with_label_values(&[cid])
                    .inc_by(d[6]);
                CAP_WIS2_EVICTED_VALID_TOTAL
                    .with_label_values(&[cid])
                    .inc_by(d[7]);
            }
            if let Some(snap) = engine.wis2_status() {
                scrape_wis2_status(&mut counter_state.wis2, cid, &snap);
            }
        }
    }

    // BUFR engines: store gauges + ingest counters.
    if let Ok(engines) = state.bufr_engines.read() {
        for engine in engines.iter() {
            let cid = engine.collection_id();
            let (stations, reports) = engine.gauges();
            BUFR_STATIONS.with_label_values(&[cid]).set(stations as i64);
            BUFR_REPORTS_STORED
                .with_label_values(&[cid])
                .set(reports as i64);
            let memory = engine.store_memory();
            let clamp = |n: u64| n.min(i64::MAX as u64) as i64;
            BUFR_STORE_BYTES
                .with_label_values(&[cid])
                .set(clamp(memory.store_bytes));
            BUFR_SNAPSHOT_BYTES
                .with_label_values(&[cid])
                .set(clamp(memory.snapshot_bytes));
            if let Some((entries, bytes)) = memory.deletion_index {
                BUFR_DELETION_INDEX_ENTRIES
                    .with_label_values(&[cid])
                    .set(clamp(entries));
                BUFR_DELETION_INDEX_BYTES
                    .with_label_values(&[cid])
                    .set(clamp(bytes));
            }
            let d = delta_counts(&mut counter_state.bufr, cid, engine.health.counters());
            BUFR_SCANS_TOTAL
                .with_label_values(&[cid, "ok"])
                .inc_by(d[0].saturating_sub(d[1]));
            BUFR_SCANS_TOTAL
                .with_label_values(&[cid, "failed"])
                .inc_by(d[1]);
            BUFR_FILES_TOTAL.with_label_values(&[cid]).inc_by(d[2]);
            BUFR_REPORTS_TOTAL
                .with_label_values(&[cid, "ingested"])
                .inc_by(d[3]);
            BUFR_REPORTS_TOTAL
                .with_label_values(&[cid, "replaced"])
                .inc_by(d[4]);
            BUFR_REPORTS_TOTAL
                .with_label_values(&[cid, "out_of_window"])
                .inc_by(d[5]);
            BUFR_REPORTS_TOTAL
                .with_label_values(&[cid, "skipped"])
                .inc_by(d[6]);
            // Not a decode failure (#1043): a NIL bulletin decodes nothing
            // because there is nothing to decode.
            BUFR_REPORTS_TOTAL
                .with_label_values(&[cid, "nil"])
                .inc_by(d[7]);
            for (kind, n) in engine_bufr::decode::FailureKind::ALL.iter().zip(&d[8..]) {
                BUFR_DECODE_FAILURES_TOTAL
                    .with_label_values(&[cid, kind.reason(), kind.label()])
                    .inc_by(*n);
            }
            if let Some(snap) = engine.wis2_status() {
                scrape_wis2_status(&mut counter_state.wis2, cid, &snap);
            }
        }
    }

    drop(counter_state);

    // Last: every process-wide cache and budget read above is now built,
    // and so in the plan.
    update_cache_plan_gauges(&crate::cache_plan::snapshot(state));
    reading
}

/// The layers every request passes through, innermost first: a caught
/// handler panic, metrics, the request log, the correlation id, CORS and
/// compression.
///
/// The panic layer sits inside the metrics and logging middleware, so a
/// panicking handler is a 500 that `http_requests_total` counts and the
/// request log records, rather than a dropped connection neither sees and
/// a proxy turns into a 502 (#1500 M5).
pub fn with_request_layers(router: axum::Router) -> axum::Router {
    with_logged_requests(router)
        .layer(tower_http::cors::CorsLayer::permissive())
        .layer(tower_http::compression::CompressionLayer::new())
}

/// [`with_request_layers`] for the operations listener (`[server]
/// ops_listen`, #586), without CORS: its address is meant to be private, and
/// permissive CORS would let any page open in a browser that reaches it read
/// `/metrics`.
pub fn with_ops_request_layers(router: axum::Router) -> axum::Router {
    with_logged_requests(router).layer(tower_http::compression::CompressionLayer::new())
}

/// The layers both listeners share: a caught panic, metrics, the request
/// log and the correlation id.
fn with_logged_requests(router: axum::Router) -> axum::Router {
    router
        .layer(tower_http::catch_panic::CatchPanicLayer::custom(
            panic_response,
        ))
        .layer(axum::middleware::from_fn(metrics_middleware))
        .layer(axum::middleware::from_fn(request_logging_middleware))
        .layer(axum::middleware::from_fn(correlation_id_middleware))
}

/// The answer to a request whose handler panicked: the generic 500 every
/// API gives an internal error, in the shared JSON form, which also
/// attaches the `ErrorReason` the request log records. The panic message
/// is logged here at ERROR and never reaches the client. This runs inside
/// the request's `http_request` span, so the event carries its request id.
fn panic_response(payload: Box<dyn std::any::Any + Send + 'static>) -> axum::response::Response {
    let message = payload
        .downcast_ref::<&str>()
        .map(|s| (*s).to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "a panic payload that is not a string".to_string());
    tracing::error!(panic = %message, "request handler panicked");
    api_common::JsonError(
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"code": "ServerError", "description": "Internal server error"})),
    )
    .into_response()
}

/// `Cache-Control` while the startup load runs (#317): the catalog grows
/// as collections are built, so a 200 or 304 that carries the short
/// metadata policy (`public, max-age=60`, the one `conditional_get` gives
/// collection lists, landing pages and collection documents) or none (WMS
/// GetCapabilities, the per-API Maps and Tiles documents) carries
/// `no-cache` instead: no browser or shared cache holds a partial list past
/// the next request, and an ETag still answers it with a 304. Data answers
/// keep their own policies. Once the load settles, nothing changes.
pub async fn loading_cache_control(
    State(state): State<AdminState>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let mut response = next.run(req).await;
    if !state.startup.is_loading()
        || !matches!(response.status(), StatusCode::OK | StatusCode::NOT_MODIFIED)
    {
        return response;
    }
    let short = response
        .headers()
        .get(header::CACHE_CONTROL)
        .is_none_or(|value| value == ds_core::http_cache::CACHE_CONTROL_SHORT);
    if short {
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            axum::http::HeaderValue::from_static("no-cache"),
        );
    }
    response
}

/// The `path` metric label and request-log `query_type` of a request no
/// route matched: one constant, never a value taken from its path.
const UNMATCHED: &str = "unmatched";

/// The MCP endpoint's path. Its transport is a fallback service, so its
/// requests match no route template; the request log names them `mcp`.
const MCP_PATH: &str = "/mcp";

/// The `method` label of the HTTP metrics: a standard method's name, else
/// `OTHER`. A request may carry any token as its method, and every label
/// value is a series kept until restart, so the label set stays fixed.
fn method_label(method: &axum::http::Method) -> &'static str {
    use axum::http::Method;
    match *method {
        Method::GET => "GET",
        Method::HEAD => "HEAD",
        Method::POST => "POST",
        Method::PUT => "PUT",
        Method::DELETE => "DELETE",
        Method::CONNECT => "CONNECT",
        Method::OPTIONS => "OPTIONS",
        Method::TRACE => "TRACE",
        Method::PATCH => "PATCH",
        _ => "OTHER",
    }
}

/// Middleware that records HTTP request metrics.
pub async fn metrics_middleware(
    matched_path: Option<MatchedPath>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let start = Instant::now();
    let method = method_label(req.method());
    let path = matched_path
        .map(|p| p.as_str().to_string())
        .unwrap_or_else(|| UNMATCHED.to_string());

    let response = next.run(req).await;

    let duration = start.elapsed().as_secs_f64();
    let status = response.status().as_u16().to_string();
    let api = response_api(&response, &path);

    // Track response body size. Axum handlers like `Json`, `Bytes`, and
    // image responses return buffered bodies whose exact length is known
    // at response-construction time and exposed via `Body::size_hint()`.
    // The `Content-Length` HTTP header is NOT set on the response object
    // at this point — hyper adds it later when serializing to the wire —
    // so reading it here always returns `None`. `size_hint().exact()`
    // works directly on the in-memory body and covers every buffered
    // response (99% of the traffic this server serves). Streaming bodies
    // return `None` from size_hint and are silently skipped, which is
    // acceptable — no handler in this codebase streams.
    if let Some(len) = http_body::Body::size_hint(response.body()).exact() {
        HTTP_RESPONSE_BYTES
            .with_label_values(&[method, path.as_str(), api])
            .inc_by(len);
    }

    HTTP_REQUESTS_TOTAL
        .with_label_values(&[method, path.as_str(), status.as_str(), api])
        .inc();
    HTTP_REQUEST_DURATION
        .with_label_values(&[method, path.as_str(), api])
        .observe(duration);

    if let Some(timing) = response.extensions().get::<ds_executor::RenderTiming>() {
        RENDER_DURATION
            .with_label_values(&[api, timing.collection.as_str(), timing.outcome.as_str()])
            .observe(timing.elapsed.as_secs_f64());
        for (phase, elapsed) in timing.phases.iter() {
            RENDER_PHASE
                .with_label_values(&[api, phase.as_str()])
                .observe(elapsed.as_secs_f64());
            if let Some(image) = timing.phases.image.filter(|_| phase.is_image()) {
                RENDER_IMAGE
                    .with_label_values(&[phase.as_str(), image.format, image.size_class()])
                    .observe(elapsed.as_secs_f64());
            }
        }
        if let Some(tiles) = timing.phases.view_tiles {
            for (source, count) in tiles.by_source() {
                WMS_VIEW_TILES
                    .with_label_values(&[source])
                    .observe(f64::from(count));
            }
        }
    }
    if let Some(tile) = response.extensions().get::<api_wms::ErrorTile>() {
        WMS_ERROR_TILES
            .with_label_values(&[tile.collection.as_str(), tile.reason])
            .inc();
    }

    response
}

/// The API of a per-API service route, from its template's mount segment.
fn template_api(template: &str) -> &str {
    template
        .trim_matches('/')
        .split('/')
        .next()
        .filter(|s| {
            matches!(
                *s,
                "edr" | "features" | "wms" | "maps" | "tiles" | "3dtiles"
            )
        })
        .unwrap_or("")
}

/// The API a response belongs to: the kind a shared-root router tagged it
/// with, else its per-API mount. A bounded label (a handful of APIs).
fn response_api<'a>(response: &'a axum::response::Response, template: &'a str) -> &'a str {
    response
        .extensions()
        .get::<api_common::ApiKind>()
        .map(|kind| kind.0)
        .unwrap_or_else(|| template_api(template))
}

/// Derive (api, collection_id, query_type) from a real URI path and the
/// matched route template.
///
/// The API comes from the template's per-API mount segment (`/edr/…`,
/// `/maps/…`); shared-root routes (#789) have none, so the logging
/// middleware prefers the kind their router tagged the response with. The
/// collection id is read from the URI at the position of `{id}` in the
/// template, so it does not depend on the mount.
///
/// Examples:
///   `/edr/collections/weather/position`, `/edr/collections/{id}/position`
///     -> ("edr", Some("weather"), "position")
///   `/tiles/collections/radar/tiles/WebMercatorQuad/5/10/20`
///     -> ("tiles", Some("radar"), "tiles")
///   `/features/collections/roads/items/42`
///     -> ("features", Some("roads"), "items")
///   `/health` -> ("", None, "health")
///   `/wms`    -> ("wms", None, "")
///   `/edr/collections/weather/nope`, no template
///     -> ("edr", Some("weather"), "unmatched")
///   `/mcp`, no template -> ("", None, "mcp")
fn classify_route<'a>(
    uri_path: &'a str,
    matched: Option<&'a str>,
) -> (&'a str, Option<&'a str>, &'a str) {
    let template = matched.unwrap_or(uri_path);
    let template_segs: Vec<&str> = template.trim_matches('/').split('/').collect();
    let uri_segs: Vec<&str> = uri_path.trim_matches('/').split('/').collect();
    let api = template_api(template);

    // Unmatched requests have no template; take the segment after the first
    // `collections` of the path itself.
    let id_index = match matched {
        Some(_) => template_segs.iter().position(|s| *s == "{id}"),
        None => uri_segs
            .iter()
            .position(|s| *s == "collections")
            .map(|i| i + 1),
    };
    let collection_id = id_index
        .and_then(|i| uri_segs.get(i).copied())
        .filter(|s| !s.is_empty());

    // Derive the query/operation type from the matched route template.
    // For e.g. `/edr/collections/{id}/position` this yields "position". A
    // request no route matched is `unmatched`, as its metrics `path` label
    // is, but for the MCP endpoint, served by a fallback: log pipelines
    // index `query_type`, so it is never a value taken from the path a
    // client sent.
    let query_type = match matched {
        Some(template) => template
            .trim_matches('/')
            .rsplit('/')
            .find(|s| !s.is_empty() && !s.starts_with('{'))
            .unwrap_or(""),
        None if uri_path == MCP_PATH => "mcp",
        None => UNMATCHED,
    };

    (api, collection_id, query_type)
}

/// Request ID attached to an incoming request via extensions so that
/// downstream middleware and handlers can correlate logs with the wire
/// `X-Request-ID` header.
#[derive(Clone, Debug)]
pub struct RequestId(pub String);

/// Maximum length of an incoming `X-Request-ID` header we will trust.
/// Anything longer is replaced with a fresh UUID to bound log-line size.
const MAX_REQUEST_ID_LEN: usize = 128;

/// Returns true if the string is a plausible request ID — only printable
/// ASCII, no control characters, bounded length. This keeps malicious
/// clients from injecting newlines or other log-forgery payloads through
/// the `X-Request-ID` header.
fn is_safe_request_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_REQUEST_ID_LEN
        && s.chars()
            .all(|c| c.is_ascii_graphic() || c == ' ' || c == '-' || c == '_')
}

/// Middleware that assigns a correlation ID to every request.
///
/// - Reads `X-Request-ID` from the incoming headers if present and safe;
///   otherwise generates a fresh UUIDv4.
/// - Stores the ID in request extensions as [`RequestId`] so downstream
///   middleware and handlers can attach it to logs.
/// - Wraps the downstream future in a tracing span carrying the ID, so
///   any log events emitted from inside the request inherit it.
/// - Echoes the final ID back to the client as `X-Request-ID`.
pub async fn correlation_id_middleware(
    mut req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use tracing::Instrument;

    let request_id = req
        .headers()
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .filter(|s| is_safe_request_id(s))
        .map(|s| s.to_string())
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

    req.extensions_mut().insert(RequestId(request_id.clone()));

    // Recorded as a string, so the text format quotes it: an id may hold
    // spaces, which must not read as fields of their own.
    let span = tracing::info_span!("http_request", request_id = request_id.as_str());
    let mut response = next.run(req).instrument(span).await;

    if let Ok(header_value) = request_id.parse() {
        response.headers_mut().insert("x-request-id", header_value);
    }

    response
}

/// Longest `User-Agent` / `Referer` value the request log keeps, in bytes,
/// cut back to a char boundary. Both are client-controlled, so the bound
/// keeps one client from inflating every log line it causes.
const MAX_LOGGED_HEADER_LEN: usize = 256;

/// Longest query string the request log keeps whole, in bytes (#586). A
/// longer one is cut at a char boundary and ends in `…`, so that a cut
/// query is not taken for the request as sent.
const MAX_LOGGED_QUERY_LEN: usize = 1024;

/// The query string as the request log records it ([`MAX_LOGGED_QUERY_LEN`]),
/// empty when there is none.
fn logged_query(query: Option<&str>) -> String {
    let query = query.unwrap_or_default();
    let shown = truncate_on_char_boundary(query, MAX_LOGGED_QUERY_LEN);
    let cut = if shown.len() < query.len() { "…" } else { "" };
    format!("{shown}{cut}")
}

/// `s` cut to at most `max` bytes, never inside a multi-byte character.
fn truncate_on_char_boundary(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// A `Referer` without its query string and fragment: both can carry
/// session tokens or other secrets of the referring page.
fn strip_referer_query(referer: &str) -> &str {
    referer
        .find(['?', '#'])
        .map_or(referer, |cut| &referer[..cut])
}

/// The value of request header `name` as the request log records it:
/// decoded lossily (a byte that is not UTF-8 becomes U+FFFD), passed
/// through `clean`, then truncated to [`MAX_LOGGED_HEADER_LEN`] bytes. An
/// absent header is an empty string, like the line's other optional strings.
fn logged_header(headers: &HeaderMap, name: header::HeaderName, clean: fn(&str) -> &str) -> String {
    headers.get(name).map_or_else(String::new, |value| {
        let decoded = String::from_utf8_lossy(value.as_bytes());
        truncate_on_char_boundary(clean(&decoded), MAX_LOGGED_HEADER_LEN).to_string()
    })
}

/// The network of a request's client, as [`request_logging_middleware`]
/// logs it (#995): all that leaves [`client_network_middleware`].
#[derive(Clone)]
struct ClientNetwork(String);

/// The network of the client of a request with `headers` that came from
/// `peer`: the client the trusted proxy names, else the peer. Empty when
/// that gives no IP address.
fn request_client_network(
    trust: ds_core::proxy::TrustedProxyHeaders,
    headers: &HeaderMap,
    peer: Option<std::net::IpAddr>,
) -> String {
    let named = ds_core::proxy::client_address(trust, |name| {
        headers
            .get_all(name)
            .iter()
            .map(|v| v.to_str().unwrap_or(""))
            .collect()
    });
    named
        .unwrap_or(peer)
        .map(ds_core::proxy::client_network)
        .unwrap_or_default()
}

/// Hands the request log the client's network when `[server]
/// log_client_network` is on (#995), as the last accepted load has it, so a
/// reload that turns it off takes effect at once. Goes outside
/// [`with_request_layers`]. The full address is dropped here.
pub async fn client_network_middleware(
    State(state): State<AdminState>,
    mut req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let trust = state
        .accepted_load
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .filter(|load| load.log_client_network)
        .map(|load| load.trust_proxy_headers);
    if let Some(trust) = trust {
        let peer = req
            .extensions()
            .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
            .map(|peer| peer.0.ip());
        let network = request_client_network(trust, req.headers(), peer);
        req.extensions_mut().insert(ClientNetwork(network));
    }
    next.run(req).await
}

/// Middleware that emits one structured INFO log line per HTTP request.
///
/// Fields: request_id, method, path, route (template), api, collection,
/// query_type, query (raw query string, cut to [`MAX_LOGGED_QUERY_LEN`]
/// bytes), user_agent, referer (without its
/// query string and fragment), status, duration_ms, result_size (bytes from
/// Content-Length header if present), and on an error response `error`.
/// `user_agent` and `referer` are cut to [`MAX_LOGGED_HEADER_LEN`] bytes and
/// are empty when the header is absent. `client_network` is there only with
/// `[server] log_client_network` ([`client_network_middleware`]). A request no route matched has
/// `query_type` `unmatched`, but `mcp` on the MCP endpoint's path.
pub async fn request_logging_middleware(
    matched_path: Option<MatchedPath>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let start = Instant::now();
    let method = req.method().to_string();
    let uri_path = req.uri().path().to_string();
    let query = logged_query(req.uri().query());
    let user_agent = logged_header(req.headers(), header::USER_AGENT, |ua| ua);
    let referer = logged_header(req.headers(), header::REFERER, strip_referer_query);
    // `None` leaves the field out of the line.
    let client_network = req.extensions().get::<ClientNetwork>().cloned();
    let client_network = client_network.as_ref().map(|network| network.0.as_str());
    let matched = matched_path.as_ref().map(|p| p.as_str().to_string());
    let request_id = req
        .extensions()
        .get::<RequestId>()
        .map(|id| id.0.clone())
        .unwrap_or_default();

    let response = next.run(req).await;

    let duration_ms = start.elapsed().as_secs_f64() * 1000.0;
    let status = response.status().as_u16();
    let result_size = response
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok());

    let (api, collection_id, query_type) = classify_route(&uri_path, matched.as_deref());
    let api = response
        .extensions()
        .get::<api_common::ApiKind>()
        .map_or(api, |kind| kind.0);

    // For ≥400 responses, API error types attach a ds_core::error::ErrorReason
    // to the response extensions so the reason survives past IntoResponse (which
    // otherwise only leaves it in the response body). The field is omitted on
    // success so 2xx logs aren't padded with `error = ""` — keeps Loki ingest
    // smaller and `| json | error != ""` filters readable.
    let error_reason = response
        .extensions()
        .get::<ds_core::error::ErrorReason>()
        .map(|r| r.0.clone());
    let duration_str = format!("{duration_ms:.3}");
    let route_str = matched.as_deref().unwrap_or("");
    let collection_str = collection_id.unwrap_or("");

    // Local macro keeps the field list in one place: future fields like
    // `cache_hit` get added once and apply to both arms.
    // tracing's macro requires the field list at the call site, so we splice
    // an optional `error = …,` token tree depending on whether a reason was
    // attached.
    macro_rules! log_request {
        ($($error_field:tt)*) => {
            tracing::info!(
                request_id = request_id.as_str(),
                method = %method,
                path = %uri_path,
                route = route_str,
                api = api,
                collection = collection_str,
                query_type = query_type,
                query = query.as_str(),
                user_agent = user_agent.as_str(),
                referer = referer.as_str(),
                client_network = client_network,
                status = status,
                duration_ms = duration_str,
                result_size = result_size,
                $($error_field)*
                "request"
            );
        };
    }

    // The reason can quote request input. Recorded as a string, like the
    // other free-text fields, the text format escapes its control
    // characters and JSON keeps it as a plain string.
    if let Some(reason) = error_reason {
        log_request!(error = reason.as_str(),);
    } else {
        log_request!();
    }

    response
}

#[cfg(test)]
mod tests {
    use super::{classify_route, collection_layer_styles, is_generic_fallback, is_safe_request_id};
    use ds_core::config::{CollectionConfig, StyleBundle};
    use std::collections::HashMap;
    use std::sync::Arc;

    /// The #320 "no colormap configured" warning keys on the resolved
    /// default being the generic normalized palette. Resolution stretches
    /// that palette onto its range (#823), so the check asks the registry.
    #[test]
    fn generic_fallback_survives_the_normalized_stretch() {
        let ctx = ds_render::StyleContext::with_builtins();
        let resolve = |name| {
            ctx.build_colormap(&ds_render::StyleSpec {
                colormap: Some(name),
                color_stops: &[],
                min: Some(0.0),
                max: Some(100.0),
            })
            .unwrap()
            .palette
        };
        let viridis = resolve("viridis");
        assert!(!viridis.normalized, "resolved stops are in data units");
        assert!(is_generic_fallback(&ctx, &viridis));
        assert!(!is_generic_fallback(&ctx, &resolve("temperature")));
    }

    /// #380: 3D Tiles content computes get their own process-lifetime pool; a
    /// cold 3D preload must never occupy WMS/Maps/Tiles render slots.
    #[test]
    fn tiles_3d_content_pool_is_not_the_raster_render_pool() {
        let result = super::load_collections(
            &ds_render::StyleContext::with_builtins(),
            &[],
            &[],
            "http://x",
            Default::default(),
            &Default::default(),
            crate::memory_caches::RenderCacheSizes::mb(
                0,
                ds_core::config::DEFAULT_RENDERED_CACHE_MB,
            ),
            super::ReusableCaches::default(),
            super::EngineReuse::default(),
        );
        let pool = &result.tiles_3d_state.content_semaphore;
        assert!(Arc::ptr_eq(pool, &api_3dtiles::CONTENT_SLOTS));
        assert!(!Arc::ptr_eq(pool, &result.wms_state.render_semaphore));
    }

    /// Resolve a collection's full style-layer map through a fresh
    /// [`ds_render::StyleContext`] + empty cache — the test-side stand-in for
    /// the per-load resolution `load_collections` performs.
    /// An engine whose styles are resolved and nothing drawn: what it says
    /// of itself, and the overlay each of its layers paints, if any.
    struct Undrawn {
        info: ds_core::map_engine::RasterInfo,
        overlay: Option<ds_core::map_engine::LayerOverlay>,
    }

    impl Undrawn {
        /// A model's fields: no overlay.
        fn of(parameters: &[ds_core::map_engine::ParameterInfo]) -> Self {
            Self {
                info: ds_core::map_engine::RasterInfo {
                    native_crs: "CRS:84".into(),
                    spatial_extent: None,
                    times: Vec::new(),
                    parameter: "msl".into(),
                    unit: "hPa".into(),
                    parameters: parameters.to_vec(),
                    vertical: None,
                    grid_size: None,
                    layer_subtitle: None,
                    reference_times: Vec::new(),
                    native_grid: None,
                },
                overlay: None,
            }
        }
    }

    impl ds_core::map_engine::MapEngine for Undrawn {
        fn get_raster_tile(
            &self,
            _: [f64; 4],
            _: u32,
            _: u32,
            _: Option<chrono::DateTime<chrono::Utc>>,
            _: &ds_core::map_engine::OutputCrs,
            _: Option<&str>,
            _: Option<f64>,
            _: Option<chrono::DateTime<chrono::Utc>>,
        ) -> Result<ds_core::map_engine::RasterTile, ds_core::error::DataServerError> {
            unreachable!("styles never render")
        }
        fn raster_info(&self) -> ds_core::map_engine::RasterInfo {
            self.info.clone()
        }
        fn layer_overlay(&self, _: &str) -> Option<ds_core::map_engine::LayerOverlay> {
            self.overlay
        }
    }

    fn layer_styles(
        collection: &CollectionConfig,
        param_names: &[ds_core::map_engine::ParameterInfo],
        bundles: &HashMap<&str, &StyleBundle>,
    ) -> HashMap<String, HashMap<String, ds_render::StyleInfo>> {
        let ctx = ds_render::StyleContext::with_builtins();
        let mut cache = HashMap::new();
        let engine = Undrawn::of(param_names);
        collection_layer_styles(&ctx, &mut cache, collection, &engine, param_names, bundles)
    }

    // --- nowcast second-pass wiring (#522) ---

    /// A minimal collection config for the nowcast wiring tests.
    fn nowcast_test_collection(
        id: &str,
        engine_type: &str,
        source: Option<&str>,
    ) -> CollectionConfig {
        CollectionConfig {
            id: id.to_string(),
            title: id.to_string(),
            description: String::new(),
            data_path: None,
            apis: vec!["wms".to_string()],
            engine_type: engine_type.to_string(),
            keywords: Vec::new(),
            license: None,
            attribution: None,
            geotiff: None,
            querydata: None,
            wms: None,
            grib: None,
            zarr: None,
            odim: None,
            cap: None,
            postgis: None,
            bufr: None,
            satellite: None,
            netcdf: None,
            csv: None,
            nowcast: source.map(|s| ds_core::config::NowcastConfig {
                source: s.to_string(),
                horizon: "PT1H".to_string(),
                step: None,
                history_frames: 2,
                poll_interval_secs: 30,
                max_generations: 2,
                max_pixels: 500_000,
                min_echo: 10.0,
                growth_decay: false,
                lightning_source: None,
                significance: Default::default(),
                impact_source: None,
                impact_name_property: "name".into(),
                impact_weight_property: None,
                radar_source: None,
            }),
            station_grid: None,
            period: None,
            preview: None,
            derive_wind: None,
            derive_geopotential_height: None,
            discovery: None,
            derive_humidity: None,
            allow_insecure_http: false,
            expected_interval: None,
        }
    }

    /// A geotiff source collection over the committed TM35FIN fixture.
    fn tm35_source_collection(id: &str) -> CollectionConfig {
        let mut c = nowcast_test_collection(id, "geotiff", None);
        c.data_path = Some("../../testdata/radar-tm35fin".into());
        c.geotiff = Some(ds_core::config::GeoTiffConfig {
            filename_template: Some("radar_tm35_%Y%m%dT%H%MZ.tif".to_string()),
            filename_pattern: None,
            timestamp_format: None,
            parameter: "reflectivity".to_string(),
            unit: "dBZ".to_string(),
            poll_interval_secs: 3600,
            tile_cache_mb: Some(ds_core::config::CacheSize::Mib(16)),
            band: 1,
            max_files: None,
            nodata: None,
            undetect: None,
            scale: None,
            offset: None,
            exclude_patterns: vec![],
            endpoint: None,
            bucket: None,
            prefix_pattern: None,
            time_window: None,
            scan_days: None,
            stac_url: None,
            stac_asset_key: "data".to_string(),
            stac_asset_allowlist: None,
        });
        c
    }

    fn health_of<'a>(result: &'a super::LoadResult, id: &str) -> &'a super::CollectionHealth {
        result
            .health
            .iter()
            .find(|h| h.id == id)
            .unwrap_or_else(|| panic!("no health entry for {id}"))
    }

    /// #1308: a per-collection cache family's churn feeds the deltas of
    /// cumulative counters and rebaselines a replaced cache without a spike;
    /// it has ghost series only for a cache with a ghost ring and a bypass
    /// series only where built with one; and a reload that removes the
    /// collection drops every one of them (#1307).
    #[test]
    fn churn_metrics_track_deltas_and_go_with_their_collection() {
        use prometheus::core::Collector;
        let metrics = |cold: u64, hot: u64, bypasses: u64, ghost_hits: Option<[u64; 3]>| {
            ds_cache::CacheMetrics {
                churn: ds_cache::Churn {
                    evicted_cold: cold,
                    evicted_hot: hot,
                    evicted_bytes: 10 * (cold + hot),
                    inserted_bytes: 100,
                    bypasses,
                    ghost_hits,
                    ..Default::default()
                },
                ..Default::default()
            }
        };
        let labelled = |family: &prometheus::IntCounterVec, value: &str| -> usize {
            family
                .collect()
                .iter()
                .flat_map(|family| family.get_metric())
                .filter(|metric| metric.get_label().iter().any(|l| l.value() == value))
                .count()
        };
        let collection = "grid-churn-metrics-test";
        let grid = &*super::GRID_CACHE_METRICS;
        let bypass = grid
            .bypass
            .as_ref()
            .expect("the grid cache counts bypasses");
        let count = |family: &prometheus::IntCounterVec, extra: &[&str]| {
            let labels: Vec<&str> = std::iter::once(collection)
                .chain(extra.iter().copied())
                .collect();
            family.with_label_values(&labels).get()
        };
        let mut seen = super::CacheSeen::default();
        for (fed, cold, ghost_within_1, bypasses) in [
            (metrics(3, 1, 2, Some([1, 2, 2])), 3, 2, 2),
            (metrics(3, 1, 2, Some([1, 2, 2])), 3, 2, 2), // repeated scrape
            (metrics(5, 1, 7, Some([2, 4, 4])), 5, 4, 7),
            (metrics(1, 0, 1, Some([0, 1, 1])), 5, 4, 7), // replaced: rebaselined
            (metrics(2, 0, 3, Some([0, 2, 2])), 6, 5, 9),
        ] {
            grid.update(collection, fed, None, &mut seen);
            assert_eq!(count(&grid.churn.evictions, &["cold"]), cold);
            assert_eq!(count(&grid.churn.ghost_hits, &["1"]), ghost_within_1);
            assert_eq!(count(bypass, &[]), bypasses);
        }
        assert_eq!(count(&grid.churn.evictions, &["hot"]), 1);
        assert_eq!(count(&grid.churn.evicted_bytes, &[]), 70);
        assert_eq!(count(&grid.churn.inserted_bytes, &[]), 100);

        let no_ring = "tile-churn-metrics-test";
        let tile = &*super::TILE_CACHE_METRICS;
        tile.update(
            no_ring,
            metrics(1, 0, 0, None),
            None,
            &mut super::CacheSeen::default(),
        );
        assert_eq!(labelled(&tile.churn.evictions, no_ring), 2);
        assert_eq!(labelled(&tile.churn.ghost_hits, no_ring), 0);
        assert!(tile.bypass.is_none());

        super::prune_collection_series(&[collection, no_ring].into_iter().collect());
        for family in [
            &grid.churn.evictions,
            &grid.churn.evicted_bytes,
            &grid.churn.inserted_bytes,
            &grid.churn.refused,
            &grid.churn.ghost_hits,
            bypass,
        ] {
            assert_eq!(labelled(family, collection), 0);
        }
        assert_eq!(labelled(&tile.churn.evictions, no_ring), 0);
    }

    #[test]
    fn collection_cache_metrics_track_deltas_and_rebaseline_on_reload() {
        for (metrics, collection) in [
            (
                &*super::GRIB_MESSAGE_CACHE_METRICS,
                "grib-message-metrics-test",
            ),
            (
                &*super::ZARR_DECODED_CACHE_METRICS,
                "zarr-decoded-metrics-test",
            ),
            (
                &*super::ZARR_ICECHUNK_PAYLOAD_CACHE_METRICS,
                "zarr-icechunk-payload-metrics-test",
            ),
            (&*super::TILE_CACHE_METRICS, "tile-cache-metrics-test"),
        ] {
            let mut previous = super::CacheSeen::default();
            for (hits, misses, bytes, capacity_bytes, expected) in [
                (0, 0, 0, 1024, [0, 0]), // no lookup yet: the series at 0
                (3, 5, 100, 1024, [3, 5]),
                (3, 5, 100, 1024, [3, 5]), // repeated scrape
                (5, 6, 200, 1024, [5, 6]),
                (0, 0, 0, 0, [5, 6]), // reload disables the cache
                (2, 4, 50, 2048, [7, 10]),
            ] {
                metrics.update(
                    collection,
                    ds_cache::CacheMetrics {
                        hits,
                        misses,
                        bytes,
                        capacity_bytes,
                        ..Default::default()
                    },
                    Some(hits),
                    &mut previous,
                );
                for (counter, expected) in metrics.counters.iter().zip(expected) {
                    assert_eq!(counter.with_label_values(&[collection]).get(), expected);
                }
                for (gauge, expected) in metrics.gauges.iter().zip([bytes, capacity_bytes]) {
                    assert_eq!(
                        gauge.with_label_values(&[collection]).get(),
                        expected as i64
                    );
                }
                if let Some(entries) = &metrics.entries {
                    assert_eq!(entries.with_label_values(&[collection]).get(), hits as i64);
                }
            }
        }
        assert!(super::TILE_CACHE_METRICS.entries.is_some());
        assert!(super::GRIB_MESSAGE_CACHE_METRICS.entries.is_none());
    }

    /// #897: u/v components give a derived speed on every API, styled with
    /// the built-in `wind_speed` default; a collection opts out with
    /// `derive_wind = false`, and with `derive_humidity = false` (#898) too
    /// registers no wrapper; a reused engine keeps its wrapper. The
    /// direction is EDR only. No committed `.sqd` carries wind: the Kenya
    /// (lat/lon) fixture's msl and 2t become FMI's u and v (newbase
    /// `kFmiWindUMS = 23`, `kFmiWindVMS = 24`).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn derived_wind_is_registered_styled_reused_and_opted_out() {
        let dir = tempfile::tempdir().unwrap();
        let name = "202604042019_202604040600_ecmwf_kenya_surface.sqd";
        let mut bytes = std::fs::read(format!("../../testdata/ecmwf-kenya/{name}")).unwrap();
        for (from, to) in [
            (
                &b"\n1\n29 Mean Sea Level Pressure (msl)\n"[..],
                &b"\n23\n7 WindUMS\n"[..],
            ),
            (b"\n4\n24 2 Metre Temperature (2t)\n", b"\n24\n7 WindVMS\n"),
        ] {
            let at = bytes.windows(from.len()).position(|w| w == from).unwrap();
            bytes.splice(at..at + from.len(), to.iter().copied());
        }
        std::fs::write(dir.path().join(name), bytes).unwrap();
        let collection = |derive_wind: Option<bool>| -> CollectionConfig {
            serde_json::from_value(serde_json::json!({
                "id": "kenya", "title": "Kenya", "description": "u/v",
                "engine_type": "querydata", "apis": ["edr", "wms", "maps", "tiles"],
                "data_path": dir.path(), "derive_wind": derive_wind,
                // Opted out of wind is opted out of every derivation
                // QueryData has.
                "derive_humidity": derive_wind.filter(|&on| !on),
            }))
            .unwrap()
        };
        let load = |collection: CollectionConfig, reuse| {
            super::load_collections(
                &ds_render::StyleContext::with_builtins(),
                &[collection],
                &[],
                "http://x",
                Default::default(),
                &Default::default(),
                crate::memory_caches::RenderCacheSizes::mb(
                    0,
                    ds_core::config::DEFAULT_RENDERED_CACHE_MB,
                ),
                super::ReusableCaches::default(),
                reuse,
            )
        };
        let has = |engine: &Arc<dyn ds_core::map_engine::MapEngine>, name: &str| {
            engine
                .raster_info()
                .parameters
                .iter()
                .any(|p| p.name == name)
        };

        let result = load(collection(None), super::EngineReuse::default());
        for engines in [
            &result.wms_state.engines,
            &result.maps_state.engines,
            &result.tiles_state.map_engines,
        ] {
            assert!(has(&engines["kenya"], "WindSpeedMS"));
            assert!(!has(&engines["kenya"], "WindDirection"));
        }
        let speed = &result.wms_state.styles["kenya/WindSpeedMS"]["default"];
        assert_eq!(speed.palette.name, "wind_speed");
        assert_eq!((speed.min, speed.max), (0.0, 40.0));
        let edr = result.edr_state.engines["kenya"].get_parameters();
        assert!(edr.contains(&"WindSpeedMS".to_string()));
        assert!(edr.contains(&"WindDirection".to_string()));
        assert_eq!(result.wind_by_id["kenya"].len(), 1);

        // A reused engine keeps its wrapper: one registered Arc throughout.
        let reused = load(
            collection(None),
            super::EngineReuse {
                engines: result.engines_by_id.clone(),
                wind: result.wind_by_id.clone(),
                plan_sized: false,
                pvol_sites: HashMap::new(),
            },
        );
        let ptr = |e: &Arc<dyn ds_core::map_engine::MapEngine>| Arc::as_ptr(e) as *const ();
        assert_eq!(
            ptr(&reused.wms_state.engines["kenya"]),
            ptr(&result.wms_state.engines["kenya"])
        );

        // Opted out: the components only, and no wrapper.
        let off = load(collection(Some(false)), super::EngineReuse::default());
        assert!(!has(&off.wms_state.engines["kenya"], "WindSpeedMS"));
        assert!(!off.edr_state.engines["kenya"]
            .get_parameters()
            .contains(&"WindSpeedMS".to_string()));
        assert!(!off.wms_state.styles.contains_key("kenya/WindSpeedMS"));
        assert!(off.wind_by_id.is_empty());
    }

    /// #1211: QueryData reports each parameter's unit from its FMI number,
    /// so the unit-gated built-in defaults style the committed fixtures'
    /// temperature and pressure layers with no `[wms]` configured, and each
    /// root layer draws its default parameter with that parameter's own
    /// style (#1161), so it is not the generic palette the #320 warning
    /// names: MEPS's `Temperature`, and Kenya's first parameter, the
    /// descriptor `Mean Sea Level Pressure (msl)`, named `msl` as its layer
    /// is (#1215).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn querydata_fixtures_take_the_unit_gated_defaults() {
        let testdata = concat!(env!("CARGO_MANIFEST_DIR"), "/../../testdata");
        let collection = |id: &str, dir: &str| -> CollectionConfig {
            serde_json::from_value(serde_json::json!({
                "id": id, "title": id, "description": "QueryData",
                "engine_type": "querydata", "apis": ["wms", "maps", "tiles"],
                "data_path": format!("{testdata}/{dir}"),
            }))
            .unwrap()
        };
        let collections = [
            collection("kenya", "ecmwf-kenya"),
            collection("meps", "meps"),
        ];
        assert!(collections.iter().all(|c| c.wms.is_none()));
        let ctx = ds_render::StyleContext::with_builtins();
        let result = super::load_collections(
            &ctx,
            &collections,
            &[],
            "http://x",
            Default::default(),
            &Default::default(),
            crate::memory_caches::RenderCacheSizes::mb(
                0,
                ds_core::config::DEFAULT_RENDERED_CACHE_MB,
            ),
            super::ReusableCaches::default(),
            super::EngineReuse::default(),
        );
        let styles = &result.wms_state.styles;
        for (layer, palette, range) in [
            ("kenya/2t", "temperature", (-90.0, 50.0)),
            ("kenya/msl", "pressure", (950.0, 1050.0)),
            ("kenya/rr1h", "precipitation", (0.0, 50.0)),
            ("meps/Temperature", "temperature", (-90.0, 50.0)),
            ("meps/Mean Sea Level Pressure", "pressure", (950.0, 1050.0)),
        ] {
            let style = &styles[layer]["default"];
            assert_eq!(style.palette.name, palette, "{layer}");
            assert_eq!((style.min, style.max), range, "{layer}");
        }

        let no_bundles = HashMap::new();
        for (collection, default) in collections.iter().zip(["kenya/msl", "meps/Temperature"]) {
            let id = collection.id.as_str();
            let info = result.wms_state.engines[id].raster_info_shared();
            let root =
                ds_render::resolve_layer_style(styles, id, None, Some(&info), "default").unwrap();
            assert_eq!(root.layer, default);
            assert!(
                super::generic_root_layer(&ctx, collection, &no_bundles, styles, id, &info)
                    .is_none(),
                "{id}"
            );
        }
    }

    /// #1215: the shipped Kenya QueryData example, loaded over its committed
    /// fixture, has no `[wms]`. Its default, `wms_parameter = "2t"`, is the
    /// descriptor `2 Metre Temperature (2t)`, named `2t` as its layer is, so
    /// the root layer draws `2t`'s own built-in temperature style on WMS,
    /// Maps and Tiles, and no generic-palette warning fires.
    #[test]
    fn querydata_kenya_example_root_layer_draws_its_default_parameter() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let text = std::fs::read_to_string(root.join("collections.d/ecmwf-kenya.toml")).unwrap();
        let mut collection: CollectionConfig = toml::from_str(&text).unwrap();
        assert!(collection.wms.is_none(), "the example needs no [wms]");
        collection.data_path = Some(
            root.join("testdata/ecmwf-kenya")
                .to_string_lossy()
                .into_owned()
                .into(),
        );
        let id = "ecmwf-kenya";
        let loaded = load_with_reuse(
            std::slice::from_ref(&collection),
            super::EngineReuse::default(),
        );
        for (engines, styles) in [
            (&loaded.wms_state.engines, &loaded.wms_state.styles),
            (&loaded.maps_state.engines, &loaded.maps_state.styles),
            (&loaded.tiles_state.map_engines, &loaded.tiles_state.styles),
        ] {
            let info = engines[id].raster_info_shared();
            assert_eq!((info.parameter.as_str(), info.unit.as_str()), ("2t", "°C"));
            let drawn =
                ds_render::resolve_layer_style(styles, id, None, Some(&info), "default").unwrap();
            assert_eq!(drawn.layer, "ecmwf-kenya/2t");
            assert_eq!(drawn.parameter, Some("2t"));
            assert_eq!(
                (
                    drawn.style.palette.name.as_str(),
                    drawn.style.min,
                    drawn.style.max
                ),
                ("temperature", -90.0, 50.0)
            );
            let ctx = ds_render::StyleContext::with_builtins();
            assert!(super::generic_root_layer(
                &ctx,
                &collection,
                &HashMap::new(),
                styles,
                id,
                &info
            )
            .is_none());
        }
        // EDR still advertises the descriptors.
        assert!(loaded.edr_state.engines[id]
            .get_parameters()
            .contains(&"2 Metre Temperature (2t)".to_string()));
    }

    /// #320 / #1161: the generic-palette warning fires only when the root
    /// map layer really draws the generic palette, as WMS, Maps and Tiles
    /// resolve it, and nothing configured chose it.
    #[test]
    fn generic_root_layer_warns_only_on_a_real_fallback() {
        use ds_core::map_engine::{ParameterInfo, RasterInfo};
        let collection = |wms: &str| -> CollectionConfig {
            toml::from_str(&format!(
                "id = \"c\"\ntitle = \"C\"\ndescription = \"C\"\n\
                 engine_type = \"querydata\"\n[querydata]\n{wms}"
            ))
            .unwrap()
        };
        let parameter = |name: &str, unit: &str| ParameterInfo {
            name: name.to_string(),
            title: name.to_string(),
            unit: unit.to_string(),
        };
        let info = |default: &str, parameters: Vec<ParameterInfo>| RasterInfo {
            native_crs: "CRS:84".to_string(),
            spatial_extent: None,
            times: Vec::new(),
            parameter: default.to_string(),
            unit: String::new(),
            parameters,
            vertical: None,
            grid_size: None,
            layer_subtitle: None,
            reference_times: Vec::new(),
            native_grid: None,
        };
        let bundles = HashMap::new();
        // The resolved root layer and its drawn parameter, when warned.
        let warned = |collection: &CollectionConfig, info: &RasterInfo| {
            let ctx = ds_render::StyleContext::with_builtins();
            let styles = layer_styles(collection, &info.parameters, &bundles);
            super::generic_root_layer(&ctx, collection, &bundles, &styles, "c", info)
                .map(|root| (root.layer.to_string(), root.parameter.map(str::to_string)))
        };
        let unstyled = collection("");
        let some = |layer: &str, parameter: Option<&str>| {
            Some((layer.to_string(), parameter.map(str::to_string)))
        };

        // A multi-parameter collection whose default takes a built-in
        // default draws it: no warning, where the collection layer alone
        // is viridis 0..1.
        let celsius = info("t", vec![parameter("t", "°C"), parameter("foo", "")]);
        assert_eq!(warned(&unstyled, &celsius), None);
        // Without a unit the temperature default does not apply: the
        // default parameter's layer is the generic fallback.
        let unitless = info("t", vec![parameter("t", ""), parameter("foo", "")]);
        assert_eq!(warned(&unstyled, &unitless), some("c/t", Some("t")));
        // A default no parameter layer is named for leaves the root layer
        // on the collection's style.
        let unnamed = info("Temp (t)", celsius.parameters.clone());
        assert_eq!(warned(&unstyled, &unnamed), some("c", None));
        // An engine that lists no parameters keeps the collection's style.
        assert_eq!(warned(&unstyled, &info("t", Vec::new())), some("c", None));

        // Configured palettes are never warned, a deliberate viridis
        // included: the collection's, or the drawn parameter's own.
        let collection_viridis = collection("[wms]\ncolormap = \"viridis\"\n");
        assert_eq!(warned(&collection_viridis, &unitless), None);
        assert_eq!(warned(&collection_viridis, &info("t", Vec::new())), None);
        let parameter_viridis =
            collection("[[wms.parameters]]\nname = \"t\"\ncolormap = \"viridis\"\n");
        assert_eq!(warned(&parameter_viridis, &unitless), None);
        // Another parameter's palette is not the drawn one's.
        let other_viridis =
            collection("[[wms.parameters]]\nname = \"foo\"\ncolormap = \"viridis\"\n");
        assert_eq!(warned(&other_viridis, &unitless), some("c/t", Some("t")));
    }

    /// The root layer of a collection whose engine draws one parameter takes
    /// that parameter's built-in default when nothing configured a palette,
    /// in every map API and EDR, instead of the generic palette the #320 warning
    /// names: here the committed GeoTIFF radar, unstyled, draws `radar_dbz`,
    /// and its styled twin keeps its deliberate viridis.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unstyled_single_parameter_root_layers_take_the_builtin_default() {
        let collection = |id: &str, wms: Option<serde_json::Value>| -> CollectionConfig {
            let mut c = serde_json::json!({
                "id": id, "title": "Radar", "description": "GeoTIFF",
                "engine_type": "geotiff", "apis": ["edr", "wms", "maps", "tiles"],
                "data_path": "../../testdata/radar",
                "geotiff": {
                    "filename_template": "radar_%Y%m%dT%H%MZ.tif",
                    "parameter": "reflectivity", "unit": "dBZ",
                },
            });
            if let Some(wms) = wms {
                c["wms"] = wms;
            }
            serde_json::from_value(c).unwrap()
        };
        let collections = [
            collection("radar", None),
            collection("styled", Some(serde_json::json!({"colormap": "viridis"}))),
        ];
        let result = super::load_collections(
            &ds_render::StyleContext::with_builtins(),
            &collections,
            &[],
            "http://x",
            Default::default(),
            &Default::default(),
            crate::memory_caches::RenderCacheSizes::mb(
                0,
                ds_core::config::DEFAULT_RENDERED_CACHE_MB,
            ),
            super::ReusableCaches::default(),
            super::EngineReuse::default(),
        );
        for styles in [
            &result.wms_state.styles,
            &result.maps_state.styles,
            &result.tiles_state.styles,
            &result.edr_state.styles,
        ] {
            assert_eq!(styles["radar"]["default"].palette.name, "radar_dbz");
            assert_eq!(styles["styled"]["default"].palette.name, "viridis");
        }
    }

    /// The events shape's strike-age layer (#504) has no `[wms]` palette in
    /// a bare config; its root layer takes the `lightning_age` default from
    /// the engine's parameter and unit. A parameter with no default is
    /// still the warned generic fallback.
    #[test]
    fn root_layer_default_styles_the_strike_age_layer() {
        use ds_core::map_engine::RasterInfo;
        let collection: CollectionConfig = toml::from_str(
            "id = \"c\"\ntitle = \"C\"\ndescription = \"C\"\nengine_type = \"postgis\"\n",
        )
        .unwrap();
        let info = |parameter: &str, unit: &str| RasterInfo {
            native_crs: "CRS:84".to_string(),
            spatial_extent: None,
            times: Vec::new(),
            parameter: parameter.to_string(),
            unit: unit.to_string(),
            parameters: Vec::new(),
            vertical: None,
            grid_size: None,
            layer_subtitle: None,
            reference_times: Vec::new(),
            native_grid: None,
        };
        let ctx = ds_render::StyleContext::with_builtins();
        let bundles = HashMap::new();
        let styles = layer_styles(&collection, &[], &bundles);
        let default = |info: &RasterInfo| {
            let root = super::generic_root_layer(&ctx, &collection, &bundles, &styles, "c", info)
                .expect("the unconfigured root layer is the generic fallback");
            super::root_layer_default(&ctx, &collection, "c", info, root)
        };

        let age = default(&info("lightning_age", "min")).expect("lightning_age default");
        assert_eq!(age.palette.name, "lightning_age");
        assert_eq!((age.min, age.max), (0.0, 60.0));
        assert!(default(&info("foo", "min")).is_none());
    }

    /// WMS GetFeatureInfo (#1064): a WMS collection whose engine answers
    /// position queries registers its EDR side for the WMS whether or not it
    /// lists `edr`, which only decides the EDR routes. A GRIB collection
    /// registers its derived-wind wrapper, so a derived speed is queryable.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn wms_collections_register_their_position_engine_without_edr() {
        use axum::{body::Body, http::Request};
        use http_body_util::BodyExt;
        use tower::ServiceExt;
        let geotiff = serde_json::json!({
            "filename_template": "radar_%Y%m%dT%H%MZ.tif",
            "parameter": "reflectivity", "unit": "dBZ",
        });
        let collections: Vec<CollectionConfig> = [
            serde_json::json!({
                "id": "radar", "title": "Radar", "description": "GeoTIFF",
                "engine_type": "geotiff", "apis": ["wms"],
                "data_path": "../../testdata/radar", "geotiff": geotiff,
            }),
            serde_json::json!({
                "id": "arpege-uv", "title": "ARPEGE", "description": "u/v",
                "engine_type": "grib", "apis": ["wms"],
                "grib": {"data_path": "../../testdata/grib-arpege-wind", "parameters": ["10u", "10v"]},
            }),
            serde_json::json!({
                "id": "radar-edr", "title": "Radar", "description": "EDR only",
                "engine_type": "geotiff", "apis": ["edr"],
                "data_path": "../../testdata/radar", "geotiff": geotiff,
            }),
        ]
        .into_iter()
        .map(|c| serde_json::from_value(c).unwrap())
        .collect();
        let result = super::load_collections(
            &ds_render::StyleContext::with_builtins(),
            &collections,
            &[],
            "http://x",
            Default::default(),
            &Default::default(),
            crate::memory_caches::RenderCacheSizes::mb(
                0,
                ds_core::config::DEFAULT_RENDERED_CACHE_MB,
            ),
            super::ReusableCaches::default(),
            super::EngineReuse::default(),
        );
        let ids = |keys: Vec<&String>| {
            let mut ids: Vec<String> = keys.into_iter().cloned().collect();
            ids.sort();
            ids
        };
        let point = &result.wms_state.point_engines;
        assert_eq!(ids(point.keys().collect()), ["arpege-uv", "radar"]);
        assert_eq!(
            ids(result.edr_state.engines.keys().collect()),
            ["radar-edr"]
        );
        assert!(point["arpege-uv"]
            .get_parameters()
            .contains(&"10si".to_string()));

        // Through the WMS: the derived speed's value at a point.
        let app = api_wms::router(Arc::new(arc_swap::ArcSwap::from_pointee(result.wms_state)));
        let response = app
            .oneshot(
                Request::builder()
                    .uri(
                        "/?SERVICE=WMS&VERSION=1.3.0&REQUEST=GetFeatureInfo\
                         &LAYERS=arpege-uv/10si&QUERY_LAYERS=arpege-uv/10si&STYLES=\
                         &CRS=CRS:84&BBOX=10,46,12,48&WIDTH=2&HEIGHT=2&I=0&J=0\
                         &INFO_FORMAT=application/json",
                    )
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let properties = &body["features"][0]["properties"];
        assert_eq!(properties["parameter"], "10si", "{body}");
        assert!(properties["value"].is_number(), "{body}");
    }

    /// A GRIB collection over the local fixture with `grib` merged into its
    /// `[grib]` table. Its id is its own: the memory plan is process-wide.
    fn grib_collection(grib: serde_json::Value) -> CollectionConfig {
        let mut table = serde_json::json!({
            "data_path": "../../testdata/grib-local", "index_format": "ecmwf-json"
        });
        for (key, value) in grib.as_object().unwrap() {
            table[key] = value.clone();
        }
        serde_json::from_value(serde_json::json!({
            "id": "resize-forecast", "title": "Forecast", "description": "GRIB",
            "engine_type": "grib", "apis": ["edr", "wms"], "grib": table
        }))
        .unwrap()
    }

    /// #1311 acceptance: a reload changing only `[grib] grid_cache_mb`
    /// reuses the engine, its poll loop and warm caches, and gives the grid
    /// cache the new size, and its plan entry the new source, once the
    /// reload is accepted. A change the cache
    /// cannot take in place (turned off, or a shrink below what keeps a
    /// 0.1° fill) builds a new engine, its cache at the new size.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reload_changing_grid_cache_mb_resizes_the_live_engine() {
        const MB: u64 = 1024 * 1024;
        let old = vec![grib_collection(serde_json::json!({ "grid_cache_mb": 256 }))];
        let first = load_with_reuse(&old, super::EngineReuse::default());
        let grib = |result: &super::LoadResult| match &result.engines_by_id["resize-forecast"] {
            super::EngineHandle::Grib(engine) => engine.clone(),
            _ => unreachable!("a GRIB engine"),
        };
        let engine = grib(&first);
        assert_eq!(engine.grid_cache_metrics().capacity_bytes, 256 * MB);

        let new = vec![grib_collection(serde_json::json!({ "grid_cache_mb": 512 }))];
        let mut reloaded = load_with_reuse(&new, reuse_pool(&old, &new, &first.engines_by_id));
        assert!(Arc::ptr_eq(&engine, &grib(&reloaded)), "the live engine");
        // Its memory-plan entry, by where its size came from.
        let planned = || {
            let scope = ds_cache::plan::Scope::Source {
                engine: "grib",
                id: "resize-forecast".into(),
            };
            ds_cache::plan::snapshot()
                .into_iter()
                .filter(|row| row.entry.id == "grid_cache" && row.entry.scope == scope)
                .map(|row| (row.entry.source.to_string(), row.usage.capacity_bytes))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            engine.grid_cache_metrics().capacity_bytes,
            256 * MB,
            "not before the reload is accepted"
        );
        // Set, the key is its source, even at the default's value (#1313).
        assert_eq!(
            planned(),
            [("collection:[grib] grid_cache_mb".to_string(), 256 * MB)]
        );
        reloaded.apply_cache_resizes();
        assert_eq!(engine.grid_cache_metrics().capacity_bytes, 512 * MB);
        assert_eq!(
            planned(),
            [("collection:[grib] grid_cache_mb".to_string(), 512 * MB)]
        );

        for (rebuilt, mb) in [
            (serde_json::json!({ "grid_cache_mb": 0 }), 0),
            (serde_json::json!({ "grid_cache_mb": 128 }), 128),
            (
                serde_json::json!({ "grid_cache_mb": 512, "poll_interval_secs": 601 }),
                512,
            ),
        ] {
            let changed = vec![grib_collection(rebuilt.clone())];
            let built = load_with_reuse(
                &changed,
                reuse_pool(&new, &changed, &reloaded.engines_by_id),
            );
            let other = grib(&built);
            assert!(!Arc::ptr_eq(&engine, &other), "{rebuilt}");
            assert_eq!(other.grid_cache_metrics().capacity_bytes, mb * MB);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn grib_level_collections_register_metadata_queries_and_reuse_one_owner() {
        use axum::{
            body::Body,
            http::{Request, StatusCode},
        };
        use tower::ServiceExt;
        let cfg: CollectionConfig = serde_json::from_value(serde_json::json!({
            "id": "forecast", "title": "Forecast", "description": "GRIB families",
            "engine_type": "grib", "apis": ["edr", "wms", "maps", "tiles"],
            "grib": {"data_path": "../../testdata/grib-local", "level_types": ["single", "pressure", "model"]}
        })).unwrap();
        let load = |reuse| {
            super::load_collections(
                &ds_render::StyleContext::with_builtins(),
                std::slice::from_ref(&cfg),
                &[],
                "http://x",
                Default::default(),
                &Default::default(),
                crate::memory_caches::RenderCacheSizes::mb(
                    0,
                    ds_core::config::DEFAULT_RENDERED_CACHE_MB,
                ),
                super::ReusableCaches::default(),
                reuse,
            )
        };
        let result = load(super::EngineReuse::default());
        assert_eq!(result.grib_engines.len(), 1);
        let id = "forecast-pressure";
        for collections in [
            &result.edr_state.collections,
            &result.wms_state.collections,
            &result.maps_state.collections,
            &result.tiles_state.collections,
        ] {
            assert_eq!(
                collections.len(),
                1,
                "only the family present in the files is registered"
            );
            assert!(collections.contains_key(id));
        }
        let edr_vertical = result.edr_state.engines[id].get_vertical_extent().unwrap();
        assert_eq!(edr_vertical.levels, [150.0]);
        assert_eq!(edr_vertical.kind, ds_core::vertical::VerticalKind::Pressure);
        for engine in [
            &result.wms_state.engines[id],
            &result.maps_state.engines[id],
            &result.tiles_state.map_engines[id],
        ] {
            assert_eq!(engine.raster_info().vertical, Some(edr_vertical.clone()));
        }
        let reused = load(super::EngineReuse {
            engines: result.engines_by_id.clone(),
            wind: result.wind_by_id.clone(),
            plan_sized: false,
            pvol_sites: HashMap::new(),
        });
        assert!(Arc::ptr_eq(
            &reused.grib_engines[0],
            &result.grib_engines[0]
        ));
        let app = api_edr::router(Arc::new(arc_swap::ArcSwap::from_pointee(result.edr_state)));
        let get = |uri: &'static str| {
            let app = app.clone();
            async move {
                let response = app
                    .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                    .await
                    .unwrap();
                let status = response.status();
                let bytes = axum::body::to_bytes(response.into_body(), 1_000_000)
                    .await
                    .unwrap();
                (
                    status,
                    serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
                )
            }
        };
        let (status, metadata) = get("/collections/forecast-pressure").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            metadata["extent"]["vertical"]["values"],
            serde_json::json!(["150"])
        );
        let (status, coverage) =
            get("/collections/forecast-pressure/position?coords=POINT(25%2060)&z=150").await;
        assert_eq!(status, StatusCode::OK, "{coverage}");
        assert_eq!(
            coverage["domain"]["axes"]["z"]["values"],
            serde_json::json!([150.0])
        );
        assert_eq!(coverage["ranges"]["q"]["shape"], serde_json::json!([1]));
        assert!(coverage["ranges"]["q"]["values"][0].is_number());
        let (status, _) = get("/collections/forecast-single").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cap_features_discovery_and_vector_tiles_use_registered_engine() {
        use axum::{
            body::Body,
            http::{Request, StatusCode},
        };
        use tower::ServiceExt;
        let fixture = tempfile::tempdir().unwrap();
        let xml = include_str!("../../engine-cap/tests/fixtures/helsinki-flood.xml")
            .replace("urn:test:helsinki-flood-1", "warning/with[brackets]")
            .replace("test@meteocore.example", "sender/with:punctuation@example");
        std::fs::write(fixture.path().join("warning.xml"), xml).unwrap();
        let cfg: CollectionConfig = serde_json::from_value(serde_json::json!({
            "id": "cap-test", "title": "Warnings", "description": "CAP API regression", "engine_type": "cap",
            "apis": ["features", "tiles"], "cap": {"data_path": fixture.path()}
        }))
        .unwrap();
        let load = |cfg| {
            super::load_collections(
                &ds_render::StyleContext::with_builtins(),
                &[cfg],
                &[],
                "http://x",
                Default::default(),
                &Default::default(),
                crate::memory_caches::RenderCacheSizes::mb(
                    0,
                    ds_core::config::DEFAULT_RENDERED_CACHE_MB,
                ),
                super::ReusableCaches::default(),
                super::EngineReuse::default(),
            )
        };
        let result = load(cfg.clone());
        let features = api_features::router(Arc::new(arc_swap::ArcSwap::from_pointee(
            result.features_state,
        )));
        let tiles = api_tiles::router(Arc::new(arc_swap::ArcSwap::from_pointee(
            result.tiles_state,
        )));
        let json = |response: axum::response::Response| async {
            serde_json::from_slice::<serde_json::Value>(
                &axum::body::to_bytes(response.into_body(), 1_000_000)
                    .await
                    .unwrap(),
            )
            .unwrap()
        };
        let response = features
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/collections/cap-test")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let metadata = json(response).await;
        assert!(metadata["links"]
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l["rel"] == "http://www.opengis.net/def/rel/ogc/1.0/tilesets-vector"));
        let listing = tiles
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/collections/cap-test/tiles")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let listing = json(listing).await;
        assert!(listing["tilesets"]
            .as_array()
            .unwrap()
            .iter()
            .any(|set| set["links"]
                .as_array()
                .unwrap()
                .iter()
                .any(|l| l["type"] == "application/vnd.mapbox-vector-tile")));
        let response = tiles
            .oneshot(
                Request::builder()
                    .uri("/collections/cap-test/tiles/WebMercatorQuad/4/4/9?f=mvt")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()["content-type"],
            "application/vnd.mapbox-vector-tile"
        );
        assert!(!axum::body::to_bytes(response.into_body(), 1_000_000)
            .await
            .unwrap()
            .is_empty());
        let response = features
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/collections/cap-test/items?bbox=170,-90,-170,90")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(json(response).await["numberMatched"], 0);
        let response = features
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/collections/cap-test/items")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let items = json(response).await;
        assert_eq!(items["features"].as_array().unwrap().len(), 1);
        for feature in items["features"].as_array().unwrap() {
            // IDs are domain values, not pre-encoded URL segments. Follow the
            // advertised self link, including encoding of sender/identifier
            // punctuation, rather than inserting the raw ID into a path.
            let href = feature["links"]
                .as_array()
                .unwrap()
                .iter()
                .find(|link| link["rel"] == "self")
                .unwrap()["href"]
                .as_str()
                .unwrap();
            let uri = href.strip_prefix("http://x/features").unwrap();
            let response = features
                .clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::OK,
                "advertised feature self link must round trip through HTTP"
            );
            let item = json(response).await;
            assert_eq!(item["id"], feature["id"]);
            assert_eq!(item["properties"], feature["properties"]);
        }
        // Tiles must work even if the operator disables the Features router.
        let mut cfg = cfg;
        cfg.apis = vec!["tiles".into()];
        let result = load(cfg);
        assert!(result.features_state.engines.is_empty());
        assert!(result.tiles_state.feature_engines.contains_key("cap-test"));
    }

    #[test]
    fn nowcast_unknown_source_fails_that_collection_only() {
        let result = super::load_collections(
            &ds_render::StyleContext::with_builtins(),
            &[nowcast_test_collection("nc", "nowcast", Some("no-such"))],
            &[],
            "http://x",
            Default::default(),
            &Default::default(),
            crate::memory_caches::RenderCacheSizes::mb(
                0,
                ds_core::config::DEFAULT_RENDERED_CACHE_MB,
            ),
            super::ReusableCaches::default(),
            super::EngineReuse::default(),
        );
        let h = health_of(&result, "nc");
        assert_eq!(h.status, super::CollectionStatus::Failed);
        assert!(
            h.error.as_deref().unwrap_or("").contains("not found"),
            "error should name the missing source: {:?}",
            h.error
        );
        assert!(!result.wms_state.engines.contains_key("nc"));
    }

    /// #1228: what EDR, WMS and 3D Tiles serve of each collection id comes
    /// from the registries a load built, never from `apis`: a nowcast's EDR
    /// answers areas alone, CSV stations have no position query, and a
    /// radar volume's network inventory, though its config lists every API,
    /// is served by none of them; its sites are.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn served_by_follows_the_registries_not_the_apis() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("pvol.h5"),
            include_bytes!("../../../testdata/pvol-cold-batch.h5"),
        )
        .unwrap();
        let volume: CollectionConfig = toml::from_str(&format!(
            r#"
id = "pvol"
title = "Volumes"
description = "test"
engine_type = "odim-volume"
apis = ["edr", "wms", "maps", "tiles", "3dtiles", "features"]
data_path = {path:?}

[odim]
prewarm_sweeps = 0
"#,
            path = dir.path().to_str().unwrap()
        ))
        .unwrap();
        let mut csv = nowcast_test_collection("weather", "csv", None);
        csv.data_path = Some("../../testdata/weather.csv".into());
        csv.apis = ["edr", "features"].map(String::from).to_vec();
        let mut nc = nowcast_test_collection("nc", "nowcast", Some("radar"));
        nc.apis = ["wms", "maps", "tiles", "features", "edr"]
            .map(String::from)
            .to_vec();
        let result = super::load_collections(
            &ds_render::StyleContext::with_builtins(),
            &[tm35_source_collection("radar"), nc, csv, volume],
            &[],
            "http://x",
            Default::default(),
            &Default::default(),
            crate::memory_caches::RenderCacheSizes::mb(
                0,
                ds_core::config::DEFAULT_RENDERED_CACHE_MB,
            ),
            super::ReusableCaches::default(),
            super::EngineReuse::default(),
        );
        let served = |id: &str| result.served_by.get(id).map(|s| (**s).clone());
        let queries = |id: &str| served(id).and_then(|s| s.edr).unwrap_or_default();
        assert_eq!(queries("nc"), ["area", "radius"]);
        assert_eq!(queries("weather"), ["locations", "area", "radius"]);
        assert_eq!(
            health_of(&result, "pvol").status,
            super::CollectionStatus::Ready
        );
        assert_eq!(served("pvol"), None, "the network inventory");
        let site = served("pvol-test").expect("the radar site");
        assert!(site.wms && site.tiles_3d, "{site:?}");
        assert!(site.edr.unwrap().iter().any(|q| q == "position"));
        // The nowcast's source lists `wms` alone: WMS serves it, EDR not.
        assert_eq!(
            served("radar"),
            Some(api_common::shared::ServedBy {
                edr: None,
                wms: true,
                tiles_3d: false,
            })
        );
    }

    /// A CSV station collection and a station grid over it (#1082).
    fn station_grid_collections(source: &str) -> Vec<CollectionConfig> {
        let mut csv = nowcast_test_collection("weather", "csv", None);
        csv.data_path = Some("../../testdata/weather.csv".into());
        csv.apis = vec!["features".to_string()];
        let mut grid = nowcast_test_collection("t2m", "station-grid", None);
        grid.description = "Analysed temperature.".to_string();
        grid.apis = ["edr", "wms", "maps", "tiles", "features"]
            .map(String::from)
            .to_vec();
        grid.station_grid = Some(ds_core::config::StationGridConfig {
            source: source.to_string(),
            parameters: vec!["temperature".into()],
            elevation_source: None,
            elevation_parameter: None,
            land_mask_source: None,
            land_mask_parameter: None,
            exclude_where: Default::default(),
            grid: ds_core::config::StationGridGeometry {
                crs: "EPSG:4326".to_string(),
                bbox: [19.0, 59.0, 32.0, 71.0],
                resolution: 0.1,
            },
            method: "adw".to_string(),
            power: None,
            correlation_length_km: None,
            max_neighbours: 8,
            search_radius_km: 150.0,
            max_age: "PT1H".to_string(),
            cadence: Some("PT1H".to_string()),
            poll_interval_secs: 60,
            precompute: 2,
        });
        vec![csv, grid]
    }

    /// A station grid over a CSV collection that lists no EDR: wired into
    /// every map API, EDR and Features (its leave-one-out residuals,
    /// #1206), with one styled layer per parameter, its provenance in every
    /// description, and GetFeatureInfo through its position query. The
    /// residuals are not EDR items.
    #[test]
    fn station_grid_wires_maps_and_edr_over_a_station_source() {
        let result = load_with_reuse(
            &station_grid_collections("weather"),
            super::EngineReuse::default(),
        );
        let h = health_of(&result, "t2m");
        assert_eq!(h.status, super::CollectionStatus::Ready, "{:?}", h.error);
        assert_eq!(result.station_grid_engines.len(), 1);
        assert!(matches!(
            result.engines_by_id.get("t2m"),
            Some(super::EngineHandle::StationGrid(_))
        ));
        assert!(result.edr_state.engines.contains_key("t2m"));
        assert!(result.wms_state.engines.contains_key("t2m"));
        assert!(result.wms_state.point_engines.contains_key("t2m"));
        assert!(result.maps_state.engines.contains_key("t2m"));
        assert!(result.tiles_state.map_engines.contains_key("t2m"));
        assert!(result.wms_state.styles.contains_key("t2m/temperature"));
        let description = &result.edr_state.collections["t2m"].description;
        assert!(
            description.starts_with(
                "Analysed temperature. Gridded on the fly from station \
                 collection 'weather' (temperature) by angular distance weighting"
            ),
            "{description}"
        );
        assert_eq!(
            &result.maps_state.collections["t2m"].description,
            description
        );
        assert!(result.features_state.engines.contains_key("t2m"));
        assert_eq!(
            &result.features_state.collections["t2m"].description,
            description
        );
        assert!(!result.edr_state.feature_engines.contains_key("t2m"));

        // Without `features` in its `apis`, no Features collection.
        let mut collections = station_grid_collections("weather");
        collections[1].apis.retain(|api| api != "features");
        let result = load_with_reuse(&collections, super::EngineReuse::default());
        assert_eq!(
            health_of(&result, "t2m").status,
            super::CollectionStatus::Ready
        );
        assert!(!result.features_state.engines.contains_key("t2m"));
    }

    /// `station_grid_loo_rmse` and `station_grid_loo_residuals` report the
    /// latest analysis computed: here the ADW analysis of `weather.csv` at
    /// 2026-01-15T12:00Z, whose RMSE the engine's independent reference
    /// (`crates/engine-station-grid/tests/reference/loo_reference.py`)
    /// gives. No analysis yet: no series.
    #[test]
    fn station_grid_loo_gauges_report_the_latest_analysis() {
        use super::Encoder as _;
        use chrono::TimeZone as _;
        use ds_core::feature_engine::FeatureEngine as _;
        let scrape = || {
            let mut text = Vec::new();
            super::TextEncoder::new()
                .encode(&super::REGISTRY.gather(), &mut text)
                .unwrap();
            String::from_utf8(text).unwrap()
        };
        let result = load_with_reuse(
            &station_grid_collections("weather"),
            super::EngineReuse::default(),
        );
        let engines = &result.station_grid_engines;
        let labels = ["t2m", "temperature"];
        super::update_station_grid_residual_gauges(engines);
        assert!(
            !scrape().contains("station_grid_loo_rmse{collection=\"t2m\""),
            "no series before an analysis"
        );

        let t = chrono::Utc.with_ymd_and_hms(2026, 1, 15, 12, 0, 0).unwrap();
        let _deadline = ds_core::deadline::enter(Some(
            std::time::Instant::now() + std::time::Duration::from_secs(60),
        ));
        let page = engines[0]
            .get_features(&ds_core::feature::FeatureQuery {
                datetime: Some(ds_core::feature::DatetimeInterval {
                    start: Some(t),
                    end: Some(t),
                }),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(page.number_matched, Some(192));
        super::update_station_grid_residual_gauges(engines);
        let rmse = super::STATION_GRID_LOO_RMSE
            .with_label_values(&labels)
            .get();
        assert!((rmse - 0.7580437671169754).abs() < 1e-9, "{rmse}");
        assert_eq!(
            super::STATION_GRID_LOO_RESIDUALS
                .with_label_values(&labels)
                .get(),
            192
        );
        let text = scrape();
        assert!(
            text.contains(
                "station_grid_loo_residuals{collection=\"t2m\",parameter=\"temperature\"} 192"
            ),
            "{text}"
        );
    }

    #[test]
    fn station_grid_needs_a_station_source() {
        let result = load_with_reuse(
            &station_grid_collections("no-such"),
            super::EngineReuse::default(),
        );
        let h = health_of(&result, "t2m");
        assert_eq!(h.status, super::CollectionStatus::Failed);
        assert!(h.error.as_deref().unwrap_or("").contains("not found"));
        assert!(!result.wms_state.engines.contains_key("t2m"));
        // The CSV source itself still loads.
        assert_eq!(
            health_of(&result, "weather").status,
            super::CollectionStatus::Ready
        );
    }

    /// A station grid keeps its engine across a reload only with its
    /// source's: never over a CSV, which every reload rebuilds.
    #[test]
    fn station_grid_reuse_follows_its_source() {
        let collections = station_grid_collections("weather");
        let built = load_with_reuse(&collections, super::EngineReuse::default());
        let old: HashMap<String, CollectionConfig> = collections
            .iter()
            .map(|c| (c.id.clone(), c.clone()))
            .collect();
        let live = built.engines_by_id.clone();
        let r = super::reusable_collections(&old, &collections, &live);
        assert!(
            r.is_empty(),
            "a CSV source is rebuilt, so is its grid: {r:?}"
        );

        // Over a source that is itself reused, an unchanged grid is too.
        let radar = tm35_source_collection("radar");
        let mut grid = collections[1].clone();
        grid.station_grid.as_mut().unwrap().source = "radar".to_string();
        let old: HashMap<String, CollectionConfig> = [
            ("radar".to_string(), radar.clone()),
            ("t2m".to_string(), grid.clone()),
        ]
        .into_iter()
        .collect();
        let new = vec![radar, grid.clone()];
        let r = super::reusable_collections(&old, &new, &live_of_any(&built, &["radar", "t2m"]));
        assert!(r.contains("t2m") && r.contains("radar"), "{r:?}");
        let mut changed = grid;
        changed.station_grid.as_mut().unwrap().max_neighbours = 4;
        let new = vec![new[0].clone(), changed];
        let r = super::reusable_collections(&old, &new, &live_of_any(&built, &["radar", "t2m"]));
        assert!(!r.contains("t2m"), "a changed grid is rebuilt");
    }

    /// The committed WGS84 radar frames (`testdata/radar`, five frames
    /// 23:15–23:35) and a rain accumulation over them (#1379).
    fn period_collections(source: &str) -> Vec<CollectionConfig> {
        let mut radar = tm35_source_collection("radar");
        radar.data_path = Some("../../testdata/radar".into());
        radar.geotiff.as_mut().unwrap().filename_template =
            Some("radar_%Y%m%dT%H%MZ.tif".to_string());
        let mut rain = nowcast_test_collection("rain", "period", None);
        rain.apis = ["wms", "maps", "tiles", "edr"].map(String::from).to_vec();
        rain.period = Some(ds_core::config::PeriodConfig {
            source: source.to_string(),
            parameter: None,
            statistic: "sum".into(),
            windows: vec!["PT20M".into(), "PT1H".into()],
            rain_rate: Some(ds_core::config::RainRateConfig {
                a: 200.0,
                b: 1.6,
                min_dbz: 7.0,
            }),
            threshold: None,
            min_coverage: 0.9,
            cadence: None,
            poll_interval_secs: 30,
            max_pixels: 250_000,
            max_reads_per_cycle: 16,
            read_strip_cells: 4 * 1024 * 1024,
        });
        vec![radar, rain]
    }

    /// #1379: a period collection over a raster source is wired to every
    /// API it lists, one layer per window and coverage, the accumulations
    /// on the precipitation palette; degraded until a poll builds a window,
    /// ready after.
    #[test]
    fn period_wires_maps_and_edr_over_a_raster_source() {
        let result = load_with_reuse(&period_collections("radar"), super::EngineReuse::default());
        let h = health_of(&result, "rain");
        assert_eq!(h.status, super::CollectionStatus::Degraded, "{:?}", h.error);
        assert_eq!(result.period_engines.len(), 1);
        assert!(matches!(
            result.engines_by_id.get("rain"),
            Some(super::EngineHandle::Period(_))
        ));
        assert!(result.edr_state.engines.contains_key("rain"));
        assert!(result.wms_state.engines.contains_key("rain"));
        assert!(result.wms_state.point_engines.contains_key("rain"));
        assert!(result.maps_state.engines.contains_key("rain"));
        assert!(result.tiles_state.map_engines.contains_key("rain"));
        for layer in [
            "rain/precipitation_amount_PT20M",
            "rain/precipitation_amount_PT1H",
            "rain/coverage_PT20M",
        ] {
            assert!(result.wms_state.styles.contains_key(layer), "{layer}");
        }
        let style = result.wms_state.styles["rain/precipitation_amount_PT1H"]
            .values()
            .next()
            .unwrap();
        assert_eq!(style.palette.name, "precipitation");
    }

    /// #1379: `/health` follows the period engine live: degraded with the
    /// windows' reasons until a poll builds one, then ready.
    #[test]
    fn period_health_turns_ready_once_a_window_is_built() {
        let fixture = concat!(env!("CARGO_MANIFEST_DIR"), "/../../testdata/radar");
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            format!(
                "[server]\nhost = \"127.0.0.1\"\nport = 8000\n\
                 [[collections]]\nid = \"radar\"\ntitle = \"t\"\ndescription = \"d\"\n\
                 engine_type = \"geotiff\"\napis = [\"wms\"]\ndata_path = \"{fixture}\"\n\
                 [collections.geotiff]\nfilename_template = \"radar_%Y%m%dT%H%MZ.tif\"\n\
                 parameter = \"reflectivity\"\nunit = \"dBZ\"\n\
                 [[collections]]\nid = \"rain\"\ntitle = \"t\"\ndescription = \"d\"\n\
                 engine_type = \"period\"\napis = [\"wms\", \"edr\"]\n\
                 [collections.period]\nsource = \"radar\"\nwindows = [\"PT20M\", \"PT1H\"]\n\
                 rain_rate = {{}}\nmax_pixels = 250000\n"
            ),
        )
        .unwrap();
        let state = crate::watcher::tests::build_state(&config_path);
        let rain = |state: &super::AdminState| {
            super::effective_health(state)
                .into_iter()
                .find(|h| h.id == "rain")
                .unwrap()
        };
        let before = rain(&state);
        assert_eq!(before.status, super::CollectionStatus::Degraded);
        assert!(before.error.unwrap().contains("waiting for the first poll"));
        let engine = state.period_engines.read().unwrap()[0].clone();
        engine.poll_once();
        let after = rain(&state);
        assert_eq!(
            after.status,
            super::CollectionStatus::Ready,
            "{:?}",
            after.error
        );
        assert!(engine
            .waiting_for()
            .unwrap()
            .contains("PT1H: the source holds 20 min"));
    }

    /// #1379: a source that is missing, not gridded observations, or lacks
    /// the parameter fails the period collection alone.
    #[test]
    fn period_bad_sources_fail_that_collection_only() {
        let failed = |configs: Vec<CollectionConfig>| {
            let result = load_with_reuse(&configs, super::EngineReuse::default());
            assert_eq!(
                health_of(&result, "radar").status,
                super::CollectionStatus::Ready
            );
            let h = health_of(&result, "rain").clone();
            assert_eq!(h.status, super::CollectionStatus::Failed);
            assert!(!result.wms_state.engines.contains_key("rain"));
            h.error.unwrap_or_default()
        };
        assert!(failed(period_collections("no-such")).contains("not found"));
        let mut nowcast = period_collections("nc");
        nowcast.push(nowcast_test_collection("nc", "nowcast", Some("radar")));
        assert!(failed(nowcast).contains("is a nowcast collection, not gridded observations"));
        let mut unknown = period_collections("radar");
        unknown[1].period.as_mut().unwrap().parameter = Some("rain_rate".into());
        assert!(failed(unknown).contains("no parameter 'rain_rate'"));
        let mut window = period_collections("radar");
        window[1].period.as_mut().unwrap().windows = vec!["one hour".into()];
        assert!(failed(window).contains("not an ISO 8601 duration"));
        // ODIM composites serve undetect as nodata (#1379 review).
        let mut odim = period_collections("dk");
        odim.push(nowcast_test_collection("dk", "odim", None));
        assert!(failed(odim).contains("is an ODIM composite, which serves undetect"));
    }

    /// #1379: an unchanged period collection keeps its engine, and the
    /// windows summed in it, only with its source's.
    #[test]
    fn period_reuse_follows_its_source() {
        let collections = period_collections("radar");
        let built = load_with_reuse(&collections, super::EngineReuse::default());
        let old: HashMap<String, CollectionConfig> = collections
            .iter()
            .map(|c| (c.id.clone(), c.clone()))
            .collect();
        let live = built.engines_by_id.clone();
        let r = super::reusable_collections(&old, &collections, &live);
        assert!(r.contains("radar") && r.contains("rain"), "{r:?}");
        let mut source = collections.clone();
        source[0].geotiff.as_mut().unwrap().tile_cache_mb = Some(8.into());
        source[0].title = "changed".into();
        let r = super::reusable_collections(&old, &source, &live);
        assert!(
            !r.contains("rain"),
            "a rebuilt source rebuilds the windows: {r:?}"
        );
        let mut changed = collections;
        changed[1].period.as_mut().unwrap().min_coverage = 0.5;
        let r = super::reusable_collections(&old, &changed, &live);
        assert!(r.contains("radar") && !r.contains("rain"), "{r:?}");
    }

    /// Live handles for `ids`, all the same engine: `reusable_collections`
    /// asks only whether one is live.
    fn live_of_any(
        built: &super::LoadResult,
        ids: &[&str],
    ) -> HashMap<String, super::EngineHandle> {
        let handle = built
            .engines_by_id
            .values()
            .next()
            .expect("an engine")
            .clone();
        ids.iter()
            .map(|id| (id.to_string(), handle.clone()))
            .collect()
    }

    #[test]
    fn nowcast_missing_lightning_source_fails_that_collection() {
        // The #549 safety property: a lightning_source that names no
        // events-shape collection fails the nowcast collection at load —
        // never silently serving cells without flash data. (A station-
        // shape postgis collection takes the same path: it is never
        // entered into the event-source registry, so the lookup misses.)
        let mut nc = nowcast_test_collection("nc", "nowcast", Some("radar"));
        nc.nowcast.as_mut().unwrap().lightning_source = Some("no-such-lightning".into());
        let result = super::load_collections(
            &ds_render::StyleContext::with_builtins(),
            &[tm35_source_collection("radar"), nc],
            &[],
            "http://x",
            Default::default(),
            &Default::default(),
            crate::memory_caches::RenderCacheSizes::mb(
                0,
                ds_core::config::DEFAULT_RENDERED_CACHE_MB,
            ),
            super::ReusableCaches::default(),
            super::EngineReuse::default(),
        );
        let h = health_of(&result, "nc");
        assert_eq!(h.status, super::CollectionStatus::Failed);
        assert!(
            h.error
                .as_deref()
                .unwrap_or("")
                .contains("lightning_source"),
            "error should name the missing lightning source: {:?}",
            h.error
        );
        assert!(!result.wms_state.engines.contains_key("nc"));
        // The base collection is unaffected.
        assert!(result.wms_state.engines.contains_key("radar"));
    }

    #[test]
    fn nowcast_missing_radar_source_fails_that_collection() {
        // #642: a radar_source that names no odim-volume collection fails
        // the nowcast collection at load, never silently serving cells
        // without beam geometry while advertising the sortables for it.
        let mut nc = nowcast_test_collection("nc", "nowcast", Some("radar"));
        nc.nowcast.as_mut().unwrap().radar_source = Some("no-such-pvol".into());
        let result = super::load_collections(
            &ds_render::StyleContext::with_builtins(),
            &[tm35_source_collection("radar"), nc],
            &[],
            "http://x",
            Default::default(),
            &Default::default(),
            crate::memory_caches::RenderCacheSizes::mb(
                0,
                ds_core::config::DEFAULT_RENDERED_CACHE_MB,
            ),
            super::ReusableCaches::default(),
            super::EngineReuse::default(),
        );
        let h = health_of(&result, "nc");
        assert_eq!(h.status, super::CollectionStatus::Failed);
        assert!(
            h.error.as_deref().unwrap_or("").contains("radar_source"),
            "error should name the missing radar source: {:?}",
            h.error
        );
        assert!(!result.wms_state.engines.contains_key("nc"));
        assert!(result.wms_state.engines.contains_key("radar"));
    }

    #[test]
    fn nowcast_of_nowcast_is_rejected() {
        let result = super::load_collections(
            &ds_render::StyleContext::with_builtins(),
            &[
                tm35_source_collection("radar"),
                nowcast_test_collection("nc1", "nowcast", Some("radar")),
                nowcast_test_collection("nc2", "nowcast", Some("nc1")),
            ],
            &[],
            "http://x",
            Default::default(),
            &Default::default(),
            crate::memory_caches::RenderCacheSizes::mb(
                0,
                ds_core::config::DEFAULT_RENDERED_CACHE_MB,
            ),
            super::ReusableCaches::default(),
            super::EngineReuse::default(),
        );
        let h = health_of(&result, "nc2");
        assert_eq!(h.status, super::CollectionStatus::Failed);
        assert!(
            h.error.as_deref().unwrap_or("").contains("chaining"),
            "error should name the chaining rejection: {:?}",
            h.error
        );
        assert!(!result.wms_state.engines.contains_key("nc2"));
        // The first-level nowcast is unaffected.
        assert!(result.wms_state.engines.contains_key("nc1"));
    }

    #[test]
    fn nowcast_wires_into_registries_and_boots_degraded() {
        let mut nc = nowcast_test_collection("nc", "nowcast", Some("radar"));
        nc.apis = vec!["wms".to_string(), "features".to_string()];
        let result = super::load_collections(
            &ds_render::StyleContext::with_builtins(),
            &[tm35_source_collection("radar"), nc],
            &[],
            "http://x",
            Default::default(),
            &Default::default(),
            crate::memory_caches::RenderCacheSizes::mb(
                0,
                ds_core::config::DEFAULT_RENDERED_CACHE_MB,
            ),
            super::ReusableCaches::default(),
            super::EngineReuse::default(),
        );
        assert!(result.wms_state.engines.contains_key("nc"));
        assert!(
            result.features_state.engines.contains_key("nc"),
            "features API must be wired when listed in apis"
        );
        assert_eq!(result.nowcast_engines.len(), 1);
        assert_eq!(result.nowcast_engines[0].source_id(), "radar");
        let h = health_of(&result, "nc");
        assert_eq!(h.status, super::CollectionStatus::Degraded);
        assert!(
            h.error
                .as_deref()
                .unwrap_or("")
                .contains("waiting for first nowcast generation"),
            "boot health should explain the degraded state: {:?}",
            h.error
        );
    }

    #[test]
    fn cross_api_tileset_links_follow_the_tiles_registries() {
        // A nowcast listing features + tiles renders only map tiles. Its
        // Features view must not advertise a vector tileset (#789); Maps
        // advertises the map tileset the Tiles service really serves.
        let mut nc = nowcast_test_collection("nc", "nowcast", Some("radar"));
        nc.apis = ["wms", "maps", "tiles", "features"]
            .map(String::from)
            .to_vec();
        let result = super::load_collections(
            &ds_render::StyleContext::with_builtins(),
            &[tm35_source_collection("radar"), nc],
            &[],
            "http://x",
            Default::default(),
            &Default::default(),
            crate::memory_caches::RenderCacheSizes::mb(
                0,
                ds_core::config::DEFAULT_RENDERED_CACHE_MB,
            ),
            super::ReusableCaches::default(),
            super::EngineReuse::default(),
        );
        assert!(result.tiles_state.map_engines.contains_key("nc"));
        assert!(!result.tiles_state.feature_engines.contains_key("nc"));
        assert!(result.features_state.engines.contains_key("nc"));
        assert!(!result.features_state.vector_tileset_ids.contains("nc"));
        assert!(result.maps_state.map_tileset_ids.contains("nc"));
        // The source lists no tiles API, so Maps must not link to tiles for it.
        assert!(!result.maps_state.map_tileset_ids.contains("radar"));
    }

    // --- reload preserves the warm render caches (ReusableCaches) ---

    /// #1028: `load_collections` sizes the rendered-image cache from the one
    /// server-wide value it is handed, never from a collection's `[wms]` block.
    #[test]
    fn rendered_cache_is_sized_by_the_server_wide_value() {
        let result = super::load_collections(
            &ds_render::StyleContext::with_builtins(),
            &[],
            &[],
            "http://x",
            Default::default(),
            &Default::default(),
            crate::memory_caches::RenderCacheSizes::mb(64, 32),
            super::ReusableCaches::default(),
            super::EngineReuse::default(),
        );
        assert_eq!(result.wms_state.rendered_cache.capacity(), 32 * 1024 * 1024);
    }

    /// #1028: the accepted load that reloads and recovery passes rebuild from
    /// carries the resolved size: `[server] rendered_cache_mb` over the
    /// deprecated `[wms]` key, else the largest `[wms]` value, else the default.
    /// #1313 review: a reload leaves a render cache's size to the plan only
    /// when the plan applies its sizes, `auto` with a total; in `auto`
    /// without one, it resizes the caches itself, as in report mode.
    #[test]
    fn render_caches_are_left_to_the_plan_only_where_it_applies() {
        let config: ds_core::config::ServerConfig = toml::from_str(
            "[server]\nhost = \"127.0.0.1\"\nport = 8000\n\
             [memory]\nmode = \"auto\"\n\
             [memory.caches]\nmetatile = { min = 512, max = 1536 }\nrendered = 300\n",
        )
        .unwrap();
        let sizes = crate::memory_caches::RenderCacheSizes::of(
            &config,
            &crate::memory_caches::CacheSettings::known(&config),
        );
        assert_eq!(
            super::PlanSized::of_sizes(&sizes, false),
            super::PlanSized::default()
        );
        assert_eq!(
            super::PlanSized::of_sizes(&sizes, true),
            super::PlanSized {
                rendered: false,
                tile: true,
                vector: true,
            }
        );
        let accepted = super::AcceptedLoad::new(
            &config,
            ds_render::StyleContext::with_builtins(),
            0,
            Default::default(),
        );
        assert_eq!(
            super::PlanSized::of(&accepted),
            super::PlanSized::of_sizes(&sizes, accepted.plans_sizes()),
            "one gate"
        );
    }

    #[test]
    fn accepted_load_resolves_the_rendered_cache_size() {
        let config = |server: &str, wms: &[u64]| -> ds_core::config::ServerConfig {
            let mut text = format!("[server]\nhost = \"127.0.0.1\"\nport = 8000\n{server}\n");
            for (i, mb) in wms.iter().enumerate() {
                text.push_str(&format!(
                    "[[collections]]\nid = \"c{i}\"\ntitle = \"t\"\ndescription = \"d\"\n\
                     apis = [\"tiles\"]\n[collections.wms]\nrendered_cache_mb = {mb}\n"
                ));
            }
            toml::from_str(&text).unwrap()
        };
        let accepted = |config: &ds_core::config::ServerConfig| {
            super::AcceptedLoad::new(
                config,
                ds_render::StyleContext::with_builtins(),
                0,
                Default::default(),
            )
            .render_cache_sizes
            .rendered
            .mb
        };
        assert_eq!(accepted(&config("rendered_cache_mb = 64", &[512])), 64);
        assert_eq!(accepted(&config("", &[128, 512])), 512);
        assert_eq!(
            accepted(&config("", &[])),
            ds_core::config::DEFAULT_RENDERED_CACHE_MB
        );
    }

    /// Load no collections with render caches of `metatile_mb` and
    /// `rendered_mb`, reusing `reuse`.
    fn load_render_caches(
        metatile_mb: u64,
        rendered_mb: u64,
        reuse: super::ReusableCaches,
    ) -> super::LoadResult {
        super::load_collections(
            &ds_render::StyleContext::with_builtins(),
            &[],
            &[],
            "http://x",
            Default::default(),
            &Default::default(),
            crate::memory_caches::RenderCacheSizes::mb(metatile_mb, rendered_mb),
            reuse,
            super::EngineReuse::default(),
        )
    }

    /// The live render caches of `result`, to hand the next load.
    fn reusable(result: &super::LoadResult) -> super::ReusableCaches {
        super::ReusableCaches {
            rendered: Some(result.wms_state.rendered_cache.clone()),
            tile: Some(result.wms_state.tile_cache.clone()),
            vector: Some(result.tiles_state.vector_tile_cache.clone()),
            plan_sized: super::PlanSized::default(),
        }
    }

    /// #1311: a reload reuses every render cache, the same `Arc`, whatever
    /// its size: a changed size is staged and applied once the reload is
    /// accepted, so a warm cache survives a size edit instead of being
    /// dumped. A disabled cache grown is built anew: it holds nothing.
    #[test]
    fn reload_resizes_render_caches_in_place() {
        const MB: u64 = 1024 * 1024;
        let rendered_mb = ds_core::config::DEFAULT_RENDERED_CACHE_MB;
        let first = load_render_caches(64, rendered_mb, super::ReusableCaches::default());
        assert!(first.cache_resizes.is_empty(), "startup builds fresh");
        let tile0 = first.wms_state.tile_cache.clone();
        let rendered0 = first.wms_state.rendered_cache.clone();
        let vector0 = first.tiles_state.vector_tile_cache.clone();
        let same = |result: &super::LoadResult| {
            Arc::ptr_eq(&tile0, &result.wms_state.tile_cache)
                && Arc::ptr_eq(&rendered0, &result.wms_state.rendered_cache)
                && Arc::ptr_eq(&vector0, &result.tiles_state.vector_tile_cache)
        };

        let mut second = load_render_caches(64, rendered_mb, reusable(&first));
        assert!(same(&second), "unchanged sizes reuse every cache");
        second.apply_cache_resizes();
        assert_eq!(tile0.capacity(), 64 * MB);

        // Changed sizes: the same caches, at the old size until accepted.
        let mut third = load_render_caches(128, rendered_mb * 2, reusable(&second));
        assert!(same(&third), "changed sizes reuse every cache too");
        assert_eq!(tile0.capacity(), 64 * MB);
        assert_eq!(rendered0.capacity(), rendered_mb * MB);
        third.apply_cache_resizes();
        assert_eq!(tile0.capacity(), 128 * MB);
        assert_eq!(rendered0.capacity(), rendered_mb * 2 * MB);
        assert_eq!(vector0.capacity_bytes(), 128 * MB);

        // A rejected reload drops its staged sizes with it.
        drop(load_render_caches(32, rendered_mb, reusable(&third)));
        assert_eq!(tile0.capacity(), 128 * MB);

        // Disabling meta-tiling resizes in place; enabling it again builds
        // a fresh cache, at the new size.
        let mut off = load_render_caches(0, rendered_mb, reusable(&third));
        assert!(Arc::ptr_eq(&tile0, &off.wms_state.tile_cache));
        off.apply_cache_resizes();
        assert_eq!(tile0.capacity(), 0);
        let on = load_render_caches(64, rendered_mb, reusable(&off));
        assert!(!Arc::ptr_eq(&tile0, &on.wms_state.tile_cache));
        assert_eq!(on.wms_state.tile_cache.capacity(), 64 * MB);
    }

    /// #1311 acceptance: `[server] metatile_cache_mb` 8192 → 6144 on reload
    /// keeps the resident meta-tiles that fit 6144 MiB, and growing back
    /// keeps them all. A shrink to sizes whose cache would have far fewer
    /// shards, 8192 → 16 MiB, builds a new cache instead: its slices would
    /// refuse every tile.
    #[test]
    fn a_reload_changing_the_metatile_cache_size_keeps_its_tiles() {
        const MB: u64 = 1024 * 1024;
        let rendered_mb = ds_core::config::DEFAULT_RENDERED_CACHE_MB;
        let first = load_render_caches(8192, rendered_mb, super::ReusableCaches::default());
        let tiles = first.wms_state.tile_cache.clone();
        // About 7 GiB of 256 KiB tiles sharing one buffer: past 6144 MiB.
        // A shard the keys' hashes favour may already evict a few: the
        // shrink's evictions are counted from here.
        tiles.fill_for_test("radar", 28_000);
        let filled = tiles.len();
        let evicted_by_fill = tiles.metrics().churn.evictions();
        assert!(tiles.weight() > 6144 * MB, "{}", tiles.weight());

        let mut smaller = load_render_caches(6144, rendered_mb, reusable(&first));
        assert!(Arc::ptr_eq(&tiles, &smaller.wms_state.tile_cache));
        assert_eq!(tiles.len(), filled, "nothing evicted before acceptance");
        smaller.apply_cache_resizes();
        assert_eq!(tiles.capacity(), 6144 * MB);
        let kept = tiles.len();
        // Each shard keeps its coldest tiles up to its slice: the cache
        // holds all but under a tile per shard of its new size.
        assert!(tiles.weight() <= 6144 * MB);
        assert!(tiles.weight() > 6144 * MB * 97 / 100, "{}", tiles.weight());
        assert!(kept < filled);
        assert_eq!(
            tiles.metrics().churn.evictions() - evicted_by_fill,
            (filled - kept) as u64
        );

        let mut larger = load_render_caches(8192, rendered_mb, reusable(&smaller));
        assert!(Arc::ptr_eq(&tiles, &larger.wms_state.tile_cache));
        larger.apply_cache_resizes();
        assert_eq!(tiles.capacity(), 8192 * MB);
        assert_eq!(tiles.len(), kept, "a growth keeps every tile");
        assert_eq!(tiles.metrics().capacity_bytes, 8192 * MB);

        let tiny = load_render_caches(16, rendered_mb, reusable(&larger));
        assert!(!Arc::ptr_eq(&tiles, &tiny.wms_state.tile_cache));
        assert_eq!(tiny.wms_state.tile_cache.capacity(), 16 * MB);
        assert_eq!(tiles.capacity(), 8192 * MB, "the live cache stays");
    }

    // --- incremental reload: engine reuse by config diff (#574) ---

    /// Run `load_collections` over `configs` handing it `reuse` engines.
    fn load_with_reuse(
        configs: &[CollectionConfig],
        reuse: super::EngineReuse,
    ) -> super::LoadResult {
        super::load_collections(
            &ds_render::StyleContext::with_builtins(),
            configs,
            &[],
            "http://x",
            Default::default(),
            &Default::default(),
            crate::memory_caches::RenderCacheSizes::mb(
                0,
                ds_core::config::DEFAULT_RENDERED_CACHE_MB,
            ),
            super::ReusableCaches::default(),
            reuse,
        )
    }

    /// The reuse pool a reload would build: previous load's engines filtered
    /// to the ids `reusable_collections` accepted (mirrors `do_reload`).
    fn reuse_pool(
        old: &[CollectionConfig],
        new: &[CollectionConfig],
        live: &HashMap<String, super::EngineHandle>,
    ) -> super::EngineReuse {
        let old_map: HashMap<String, CollectionConfig> =
            old.iter().map(|c| (c.id.clone(), c.clone())).collect();
        let eligible = super::reusable_collections(&old_map, new, live);
        super::EngineReuse {
            engines: live
                .iter()
                .filter(|(id, _)| eligible.contains(id.as_str()))
                .map(|(id, e)| (id.clone(), e.clone()))
                .collect(),
            wind: HashMap::new(),
            plan_sized: false,
            pvol_sites: HashMap::new(),
        }
    }

    #[test]
    fn diff_by_identity_splits_removed_added_reused() {
        let a = Arc::new(1);
        let b = Arc::new(2);
        let c = Arc::new(3);
        let (removed, added) =
            super::diff_by_identity(&[a.clone(), b.clone()], &[b.clone(), c.clone()]);
        assert_eq!(removed.len(), 1);
        assert!(Arc::ptr_eq(&removed[0], &a));
        assert_eq!(added.len(), 1);
        assert!(Arc::ptr_eq(&added[0], &c));
    }

    #[test]
    fn unchanged_collection_reuses_the_live_engine_arc() {
        let configs = vec![tm35_source_collection("radar")];
        let first = load_with_reuse(&configs, super::EngineReuse::default());
        assert_eq!(first.geotiff_engines.len(), 1);
        assert!(first.engines_by_id.contains_key("radar"));

        // Same config → the second load hands back the SAME engine Arc.
        let second = load_with_reuse(
            &configs,
            reuse_pool(&configs, &configs, &first.engines_by_id),
        );
        assert!(
            Arc::ptr_eq(&first.geotiff_engines[0], &second.geotiff_engines[0]),
            "unchanged collection must reuse the live engine by identity"
        );
        // The reused engine is re-registered for the NEXT reload's pool.
        assert!(second.engines_by_id.contains_key("radar"));

        // Any config field difference (here: title) → rebuild.
        let mut changed = configs.clone();
        changed[0].title = "renamed".to_string();
        let third = load_with_reuse(
            &changed,
            reuse_pool(&configs, &changed, &second.engines_by_id),
        );
        assert!(
            !Arc::ptr_eq(&second.geotiff_engines[0], &third.geotiff_engines[0]),
            "changed collection must be rebuilt"
        );
    }

    #[test]
    fn nowcast_reuses_only_when_source_is_reused_too() {
        let configs = vec![
            tm35_source_collection("radar"),
            nowcast_test_collection("nc", "nowcast", Some("radar")),
        ];
        let first = load_with_reuse(&configs, super::EngineReuse::default());
        assert_eq!(first.nowcast_engines.len(), 1);

        // Nothing changed → both the source and the derived wrapper reuse.
        let second = load_with_reuse(
            &configs,
            reuse_pool(&configs, &configs, &first.engines_by_id),
        );
        assert!(Arc::ptr_eq(
            &first.geotiff_engines[0],
            &second.geotiff_engines[0]
        ));
        assert!(Arc::ptr_eq(
            &first.nowcast_engines[0],
            &second.nowcast_engines[0]
        ));

        // Source config changed → the nowcast's own TOML is untouched but its
        // wrapped engine was rebuilt, so the wrapper must rebuild with it.
        let mut changed = configs.clone();
        changed[0].title = "renamed".to_string();
        let third = load_with_reuse(
            &changed,
            reuse_pool(&configs, &changed, &second.engines_by_id),
        );
        assert!(!Arc::ptr_eq(
            &second.geotiff_engines[0],
            &third.geotiff_engines[0]
        ));
        assert!(
            !Arc::ptr_eq(&second.nowcast_engines[0], &third.nowcast_engines[0]),
            "nowcast must rebuild when its source engine was rebuilt"
        );
    }

    /// A reload that keeps a satellite collection's config keeps its engine
    /// and so the scans it holds in memory. A changed config gets a new
    /// engine, and dropping the old one does not take the new one's scans.
    #[test]
    fn satellite_reload_keeps_the_scans_of_the_engine_it_keeps() {
        const C13: &str =
            "OR_ABI-L2-CMIPF-M6C13_G19_s20262681900199_e20262681909519_c20262681909592.nc";
        let dir = tempfile::tempdir().unwrap();
        std::fs::copy(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../testdata/goes19-abi")
                .join(C13),
            dir.path().join(C13),
        )
        .unwrap();
        let mut collection = nowcast_test_collection("goes19-reload", "satellite", None);
        collection.satellite = Some(ds_core::config::SatelliteConfig {
            provider: "goes-r".into(),
            data_path: Some(dir.path().to_string_lossy().into_owned().into()),
            endpoint: None,
            bucket: None,
            time_window: None,
            poll_interval_secs: 60,
            composites: Vec::new(),
            products: vec![ds_core::config::SatelliteProductConfig {
                parameter: "ir_10_3".into(),
                title: "IR 10.3 µm brightness temperature".into(),
                unit: "K".into(),
                product: "ABI-L2-CMIPF".into(),
                band: Some(13),
                variable: "CMI".into(),
            }],
        });
        let configs = vec![collection];
        let first = load_with_reuse(&configs, super::EngineReuse::default());
        let live = first.satellite_engines[0].clone();
        live.poll_once();
        let held = live.frame_window();
        assert!(held.bytes > 0);
        assert_eq!(held.resident_bytes, held.bytes);

        // Unchanged: the same engine, and its scans stay in memory once the
        // previous load's handles go.
        let second = load_with_reuse(
            &configs,
            reuse_pool(&configs, &configs, &first.engines_by_id),
        );
        assert!(Arc::ptr_eq(&live, &second.satellite_engines[0]));
        drop(first);
        assert_eq!(live.frame_window(), held);

        // Changed: a new engine ingests its own scans, and dropping the old
        // engine leaves them.
        let mut changed = configs.clone();
        changed[0].title = "renamed".to_string();
        let third = load_with_reuse(
            &changed,
            reuse_pool(&configs, &changed, &second.engines_by_id),
        );
        let rebuilt = third.satellite_engines[0].clone();
        assert!(!Arc::ptr_eq(&live, &rebuilt));
        rebuilt.poll_once();
        drop(second);
        drop(live);
        assert_eq!(rebuilt.frame_window(), held);
    }

    /// A NetCDF collection serves EDR (#1067), its default `apis` included,
    /// and its WMS layers answer GetFeatureInfo whether or not it lists
    /// `edr`; every API serves the wind speed derived from its grid-relative
    /// 10 m components, and EDR alone their direction, turned to true north
    /// (#897). A reload keeping its config keeps its engine, open files and
    /// wrapper; a changed config builds anew.
    #[test]
    fn netcdf_serves_edr_and_derived_wind_and_is_reused_across_reloads() {
        let meps = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../testdata/meps-netcdf")
            .to_string_lossy()
            .into_owned();
        let mut collection = nowcast_test_collection("meps-reload", "netcdf", None);
        collection.apis = vec!["wms".into(), "maps".into(), "tiles".into()];
        collection.netcdf = Some(
            toml::from_str(&format!(
                "data_path = {meps:?}\n\
                 variables = [\"air_temperature_2m\", \"x_wind_10m\", \"y_wind_10m\"]"
            ))
            .unwrap(),
        );
        let mut with_edr = collection.clone();
        with_edr.id = "meps-edr".into();
        // The default: `apis` left out of the config.
        with_edr.apis = vec!["edr".into()];
        let configs = vec![collection, with_edr];
        let first = load_with_reuse(&configs, super::EngineReuse::default());
        assert_eq!(first.netcdf_engines.len(), 2);
        for id in ["meps-reload", "meps-edr"] {
            let health = first.health.iter().find(|h| h.id == id).unwrap();
            assert_eq!(health.status, super::CollectionStatus::Ready, "{id}");
        }
        let edr = &first.edr_state.engines;
        assert!(edr.contains_key("meps-edr") && !edr.contains_key("meps-reload"));
        let parameters = edr["meps-edr"].get_parameters();
        assert!(parameters.contains(&"wind_speed_10m".to_string()));
        assert!(parameters.contains(&"wind_direction_10m".to_string()));
        assert!(!first
            .wms_state
            .styles
            .contains_key("meps-reload/wind_direction_10m"));
        assert!(first.wms_state.point_engines.contains_key("meps-reload"));
        assert!(!first.wms_state.point_engines.contains_key("meps-edr"));
        let speed = &first.wms_state.styles["meps-reload/wind_speed_10m"]["default"];
        assert_eq!(speed.palette.name, "wind_speed");
        assert!(first.maps_state.engines.contains_key("meps-reload"));
        assert!(first.tiles_state.map_engines.contains_key("meps-reload"));
        // The recovery loop compares the engine's own variables.
        assert_eq!(first.netcdf_parameters["meps-reload"].len(), 3);
        let live = first.netcdf_engines[0].clone();
        live.poll_once();
        assert_eq!(live.times().len(), 6);

        let second = load_with_reuse(
            &configs,
            super::EngineReuse {
                wind: first.wind_by_id.clone(),
                ..reuse_pool(&configs, &configs, &first.engines_by_id)
            },
        );
        assert!(Arc::ptr_eq(&live, &second.netcdf_engines[0]));
        let ptr = |e: &Arc<dyn ds_core::map_engine::MapEngine>| Arc::as_ptr(e) as *const ();
        assert_eq!(
            ptr(&second.wms_state.engines["meps-reload"]),
            ptr(&first.wms_state.engines["meps-reload"]),
            "the reused engine keeps its wrapper"
        );

        let mut changed = configs.clone();
        changed[0].title = "renamed".to_string();
        let third = load_with_reuse(
            &changed,
            reuse_pool(&configs, &changed, &second.engines_by_id),
        );
        assert!(!Arc::ptr_eq(&live, &third.netcdf_engines[0]));
    }

    /// #1213: the shipped local Zarr example, loaded over its committed
    /// fixture. The engine serves each variable in the display unit of its
    /// CF `units` (K as °C, Pa as hPa, `kg m**-2 s**-1` as mm/h), so every
    /// layer takes the built-in default its name and served unit select,
    /// with no style in the example; the collection's own style is the
    /// pressure palette over its own range, for `msl`, the first variable.
    #[test]
    fn zarr_example_layers_get_default_styles() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let text =
            std::fs::read_to_string(root.join("collections.d/zarr-era5-t2m-local.toml")).unwrap();
        let mut collection: CollectionConfig = toml::from_str(&text).unwrap();
        let wms = collection.wms.as_ref().unwrap();
        assert!(wms.parameters.is_empty() && wms.styles.is_empty());
        collection.zarr.as_mut().unwrap().data_path = Some(
            root.join("testdata/zarr-era5-t2m")
                .to_string_lossy()
                .into_owned()
                .into(),
        );
        let id = "zarr-era5-t2m-local";
        let loaded = load_with_reuse(&[collection], super::EngineReuse::default());
        let styles = &loaded.wms_state.styles;
        let style = |name: &str| {
            let s = &styles[&format!("{id}/{name}")]["default"];
            (s.palette.name.as_str(), s.min, s.max)
        };
        for (name, expected) in [
            ("t2m", ("temperature", -90.0, 50.0)),
            ("t2m_packed", ("temperature", -90.0, 50.0)),
            ("msl", ("pressure", 950.0, 1050.0)),
            ("mtpr", ("precipitation_rate", 0.0, 30.0)),
        ] {
            assert_eq!(style(name), expected, "{name}");
        }
        let parent = &styles[id]["default"];
        assert_eq!(
            (parent.palette.name.as_str(), parent.min, parent.max),
            ("pressure", 950.0, 1050.0)
        );
        let info = loaded.wms_state.engines[id].raster_info();
        assert_eq!(
            (info.parameter.as_str(), info.unit.as_str()),
            ("msl", "hPa")
        );
        let units: HashMap<String, String> = info
            .parameters
            .into_iter()
            .map(|p| (p.name, p.unit))
            .collect();
        for (name, unit) in [
            ("t2m", "°C"),
            ("t2m_packed", "°C"),
            ("msl", "hPa"),
            ("mtpr", "mm/h"),
        ] {
            assert_eq!(units[name], unit, "{name}");
        }
        let descriptions = loaded.edr_state.engines[id].get_parameter_descriptions();
        assert_eq!(descriptions["mtpr"].unit, "mm/h");
    }

    /// #1067 PR 6, #1209: the shipped local MEPS example, loaded over its
    /// committed sample. Every layer has its style at load: the layers the
    /// example does not configure take the built-in default their name and
    /// served unit select (the temperature in °C, MSLP in hPa, the
    /// run-start accumulation in mm, relative humidity and cloud cover in %
    /// from the files' unit `1` and fraction standard names, the gusts,
    /// the per-step precipitation derived from the run-start accumulation
    /// (#1165), on the per-step precipitation palette, and the dew point
    /// derived from the temperature and relative humidity, in °C, #898), the
    /// wind components keep their narrower entries, and the collection's
    /// own style is the temperature palette over its own range. WMS, Maps,
    /// Tiles and EDR all list the per-step layer.
    #[test]
    fn meps_netcdf_example_layers_get_default_styles() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let text =
            std::fs::read_to_string(root.join("collections.d/meps-netcdf-local.toml")).unwrap();
        let mut collection: CollectionConfig = toml::from_str(&text).unwrap();
        collection.netcdf.as_mut().unwrap().data_path = Some(
            root.join("testdata/meps-netcdf")
                .to_string_lossy()
                .into_owned()
                .into(),
        );
        let loaded = load_with_reuse(&[collection], super::EngineReuse::default());
        let styles = &loaded.wms_state.styles;
        let style = |name: &str| {
            let s = &styles[&format!("meps-netcdf-local/{name}")]["default"];
            (s.palette.name.as_str(), s.min, s.max)
        };
        for (name, expected) in [
            ("air_temperature_2m", ("temperature", -90.0, 50.0)),
            ("wind_speed_of_gust", ("wind_speed", 0.0, 40.0)),
            ("wind_speed_10m", ("wind_speed", 0.0, 40.0)),
            ("air_pressure_at_sea_level", ("pressure", 950.0, 1050.0)),
            (
                "precipitation_amount_acc",
                ("precipitation_accumulation", 0.0, 200.0),
            ),
            ("relative_humidity_2m", ("humidity", 0.0, 100.0)),
            ("cloud_area_fraction", ("cloud_cover", 0.0, 100.0)),
            ("precipitation_amount", ("precipitation", 0.0, 50.0)),
            // Derived from the temperature and relative humidity (#898).
            ("dew_point_temperature_2m", ("temperature", -90.0, 50.0)),
            // Configured by the example.
            ("x_wind_10m", ("diverging", -20.0, 20.0)),
            ("y_wind_10m", ("diverging", -20.0, 20.0)),
        ] {
            assert_eq!(style(name), expected, "{name}");
        }
        let id = "meps-netcdf-local";
        for (api, info) in [
            ("maps", loaded.maps_state.engines[id].raster_info()),
            ("tiles", loaded.tiles_state.map_engines[id].raster_info()),
        ] {
            let per_step = info
                .parameters
                .iter()
                .find(|p| p.name == "precipitation_amount")
                .unwrap_or_else(|| panic!("{api}"));
            assert_eq!(
                per_step.title, "Precipitation amount (1 h accumulation)",
                "{api}"
            );
        }
        let edr = &loaded.edr_state.engines[id];
        assert!(edr
            .get_parameters()
            .contains(&"precipitation_amount".to_string()));
        assert_eq!(
            edr.get_parameter_descriptions()["precipitation_amount"].unit,
            "mm"
        );
        let parent = &styles["meps-netcdf-local"]["default"];
        assert_eq!(
            (parent.palette.name.as_str(), parent.min, parent.max),
            ("temperature", -90.0, 50.0)
        );
        let units: HashMap<String, String> = loaded.wms_state.engines["meps-netcdf-local"]
            .raster_info()
            .parameters
            .into_iter()
            .map(|p| (p.name, p.unit))
            .collect();
        for (name, unit) in [
            ("air_temperature_2m", "°C"),
            ("air_pressure_at_sea_level", "hPa"),
            ("precipitation_amount_acc", "mm"),
            ("precipitation_amount", "mm"),
            ("relative_humidity_2m", "%"),
            ("cloud_area_fraction", "%"),
            ("wind_speed_10m", "m/s"),
            ("dew_point_temperature_2m", "°C"),
        ] {
            assert_eq!(units[name], unit, "{name}");
        }
    }

    /// #1067 PR 8, #1209: the shipped local MEPS pressure-level example,
    /// loaded over its committed sample. The layers advertise the pressure
    /// axis (WMS ELEVATION, EDR `z`), and every layer, the derived
    /// `wind_speed_pl`, `geopotential_height_pl` and
    /// `dew_point_temperature_pl` (#898) included, takes the
    /// built-in default its name and served unit select: the temperature in
    /// °C, geopotential as stored in m^2/s^2 and its height in gpm over the
    /// same heights (#948), relative humidity in %, the wind on twice the
    /// surface scale, for the jet.
    #[test]
    fn meps_netcdf_pressure_level_example_serves_its_levels_and_styles() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let text =
            std::fs::read_to_string(root.join("collections.d/meps-netcdf-pl-local.toml")).unwrap();
        let mut collection: CollectionConfig = toml::from_str(&text).unwrap();
        collection.netcdf.as_mut().unwrap().data_path = Some(
            root.join("testdata/meps-netcdf-pl")
                .to_string_lossy()
                .into_owned()
                .into(),
        );
        let id = "meps-netcdf-pl-local";
        let loaded = load_with_reuse(&[collection], super::EngineReuse::default());
        let levels = ds_core::vertical::VerticalDimension::new(
            ds_core::vertical::VerticalKind::Pressure,
            vec![1000.0, 850.0, 500.0, 300.0],
        );
        let info = loaded.wms_state.engines[id].raster_info();
        assert_eq!(info.vertical.as_ref(), Some(&levels));
        assert_eq!(
            loaded.edr_state.engines[id].get_vertical_extent(),
            Some(levels)
        );
        let styles = &loaded.wms_state.styles;
        let style = |name: &str| {
            let s = &styles[&format!("{id}/{name}")]["default"];
            (s.palette.name.as_str(), s.min, s.max)
        };
        for (name, expected) in [
            ("air_temperature_pl", ("temperature", -90.0, 50.0)),
            ("x_wind_pl", ("diverging", -80.0, 80.0)),
            ("y_wind_pl", ("diverging", -80.0, 80.0)),
            ("wind_speed_pl", ("wind_speed", 0.0, 80.0)),
            (
                "geopotential_pl",
                (
                    "viridis",
                    0.0,
                    21_000.0 * ds_core::geopotential::STANDARD_GRAVITY,
                ),
            ),
            ("geopotential_height_pl", ("viridis", 0.0, 21_000.0)),
            ("relative_humidity_pl", ("humidity", 0.0, 100.0)),
            ("dew_point_temperature_pl", ("temperature", -90.0, 50.0)),
        ] {
            assert_eq!(style(name), expected, "{name}");
        }
        let units: HashMap<String, String> = info
            .parameters
            .iter()
            .map(|p| (p.name.clone(), p.unit.clone()))
            .collect();
        assert_eq!(units["geopotential_pl"], "m^2/s^2");
        assert_eq!(units["geopotential_height_pl"], "gpm");
        assert_eq!(units["dew_point_temperature_pl"], "°C");
        assert!(loaded.edr_state.engines[id]
            .get_parameters()
            .contains(&"geopotential_height_pl".to_string()));
        let parent = &styles[id]["default"];
        assert_eq!(
            (parent.palette.name.as_str(), parent.min, parent.max),
            ("temperature", -90.0, 50.0)
        );
    }

    /// #948, #898: each derivation is its own opt-out. Without the height
    /// the MEPS pressure levels still derive their wind speed and dew
    /// point; with none, no wrapper is registered.
    #[test]
    fn meps_netcdf_pressure_levels_opt_out_of_each_derivation() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let text =
            std::fs::read_to_string(root.join("collections.d/meps-netcdf-pl-local.toml")).unwrap();
        let mut collection: CollectionConfig = toml::from_str(&text).unwrap();
        collection.netcdf.as_mut().unwrap().data_path = Some(
            root.join("testdata/meps-netcdf-pl")
                .to_string_lossy()
                .into_owned()
                .into(),
        );
        let id = "meps-netcdf-pl-local";
        collection.derive_geopotential_height = Some(false);
        let loaded = load_with_reuse(std::slice::from_ref(&collection), Default::default());
        let names: Vec<String> = loaded.wms_state.engines[id]
            .raster_info()
            .parameters
            .into_iter()
            .map(|p| p.name)
            .collect();
        assert!(names.contains(&"wind_speed_pl".to_string()), "{names:?}");
        assert!(names.contains(&"geopotential_pl".to_string()));
        assert!(!names.contains(&"geopotential_height_pl".to_string()));
        assert!(!loaded.edr_state.engines[id]
            .get_parameters()
            .contains(&"geopotential_height_pl".to_string()));
        assert!(!loaded
            .wms_state
            .styles
            .contains_key(&format!("{id}/geopotential_height_pl")));
        assert!(names.contains(&"dew_point_temperature_pl".to_string()));
        assert_eq!(loaded.wind_by_id[id].len(), 1);

        collection.derive_humidity = Some(false);
        let no_humidity = load_with_reuse(std::slice::from_ref(&collection), Default::default());
        assert!(!no_humidity.edr_state.engines[id]
            .get_parameters()
            .contains(&"dew_point_temperature_pl".to_string()));
        assert!(no_humidity.edr_state.engines[id]
            .get_parameters()
            .contains(&"wind_speed_pl".to_string()));

        collection.derive_wind = Some(false);
        let plain = load_with_reuse(&[collection], Default::default());
        assert!(plain.wind_by_id.is_empty());
        assert!(!plain
            .wms_state
            .styles
            .contains_key(&format!("{id}/wind_speed_pl")));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn nowcast_geojson_reload_preserves_serving_and_adopts_edited_file() {
        use ds_core::feature::{DatetimeInterval, FeatureQuery, PropertyValue};
        use ds_core::feature_engine::FeatureEngine;
        use ds_core::map_engine::{MapEngine, OutputCrs};
        let dir = tempfile::tempdir().unwrap();
        let radar_dir = dir.path().join("radar");
        std::fs::create_dir(&radar_dir).unwrap();
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../testdata/radar-tm35fin/radar_tm35_20260406T0640Z.tif");
        for name in [
            "radar_tm35_20260406T0635Z.tif",
            "radar_tm35_20260406T0640Z.tif",
        ] {
            std::fs::copy(&fixture, radar_dir.join(name)).unwrap();
        }
        let areas_path = dir.path().join("areas.geojson");
        let write_area = |name: &str| {
            std::fs::write(&areas_path, serde_json::to_vec(&serde_json::json!({
            "type":"FeatureCollection", "features":[{"type":"Feature", "id":"area",
            "properties":{"name":name}, "geometry":{"type":"Polygon", "coordinates":[[[5,45],[50,45],[50,80],[5,80],[5,45]]]}}]
        })).unwrap()).unwrap()
        };
        write_area("Before");
        let mut radar = tm35_source_collection("radar");
        radar.data_path = Some(radar_dir.to_str().unwrap().into());
        radar.geotiff.as_mut().unwrap().poll_interval_secs = 1;
        let mut areas = nowcast_test_collection("areas", "geojson", None);
        areas.data_path = Some(areas_path.to_str().unwrap().into());
        areas.apis = vec!["features".into()];
        let mut nc = nowcast_test_collection("nc", "nowcast", Some("radar"));
        nc.apis = vec!["wms".into(), "features".into(), "edr".into()];
        let cfg = nc.nowcast.as_mut().unwrap();
        cfg.impact_source = Some("areas".into());
        cfg.max_pixels = 65_536;
        cfg.horizon = "PT5M".into();
        let configs = vec![nc, areas, radar]; // declaration-order independent
        let first = load_with_reuse(&configs, super::EngineReuse::default());
        let engine = &first.nowcast_engines[0];
        engine.poll_once();
        assert!(engine.has_data());
        let info = engine.raster_info();
        let anchor = info.reference_times[0];
        let query = FeatureQuery {
            datetime: Some(DatetimeInterval {
                start: Some(anchor),
                end: Some(anchor),
            }),
            ..Default::default()
        };
        let cells = engine.get_features(&query).unwrap().features;
        assert!(
            !cells.is_empty(),
            "committed real radar fixture must produce cells"
        );
        assert_eq!(
            cells[0].properties.get("impact_over"),
            Some(&PropertyValue::String("Before".into()))
        );
        let bbox = info.spatial_extent.unwrap();
        let render = || {
            engine
                .get_raster_tile(
                    bbox,
                    64,
                    64,
                    Some(anchor),
                    &OutputCrs::Wgs84,
                    None,
                    None,
                    Some(anchor),
                )
                .unwrap()
        };
        let pixels = render().values.iter_values().collect::<Vec<_>>();
        write_area("After");
        let mut second = load_with_reuse(
            &configs,
            reuse_pool(&configs, &configs, &first.engines_by_id),
        );
        assert!(Arc::ptr_eq(engine, &second.nowcast_engines[0]));
        assert!(Arc::ptr_eq(
            &first.geotiff_engines[0],
            &second.geotiff_engines[0]
        ));
        assert!(!Arc::ptr_eq(
            &first.features_state.engines["areas"],
            &second.features_state.engines["areas"]
        ));
        assert_eq!(
            second.features_state.engines["areas"]
                .get_features(&FeatureQuery::default())
                .unwrap()
                .features[0]
                .properties
                .get("name"),
            Some(&PropertyValue::String("After".into()))
        );
        assert_eq!(second.nowcast_dependency_updates.len(), 1);
        assert_eq!(
            engine.get_features(&query).unwrap().features[0].properties,
            cells[0].properties
        );
        second.apply_nowcast_dependency_updates();
        assert_eq!(engine.raster_info().reference_times, info.reference_times);
        assert_eq!(render().values.iter_values().collect::<Vec<_>>(), pixels);
        assert!(second.nowcast_dependency_updates.is_empty());
        let (removed, added) =
            super::diff_by_identity(&first.nowcast_engines, &second.nowcast_engines);
        assert!(
            removed.is_empty() && added.is_empty(),
            "reuse must not stop or double-spawn the poller"
        );

        std::fs::copy(&fixture, radar_dir.join("radar_tm35_20260406T0645Z.tif")).unwrap();
        let raster = first.geotiff_engines[0].clone();
        let poller = crate::poll_runtime().spawn(async move { raster.poll_loop().await });
        let next = anchor + chrono::Duration::minutes(5);
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !first.geotiff_engines[0].raster_info().times.contains(&next) {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        first.geotiff_engines[0].shutdown();
        poller.await.unwrap();
        engine.poll_once();
        let current = engine
            .get_features(&FeatureQuery::default())
            .unwrap()
            .features;
        assert!(!current.is_empty());
        assert_eq!(
            current[0].properties.get("impact_over"),
            Some(&PropertyValue::String("After".into()))
        );
        assert_eq!(
            engine.get_features(&query).unwrap().features[0].properties,
            cells[0].properties
        );

        // A reused candidate must still validate missing and wrong-kind deps.
        let mut missing = configs.clone();
        missing.retain(|c| c.id != "areas");
        let rejected = load_with_reuse(
            &missing,
            reuse_pool(&configs, &missing, &second.engines_by_id),
        );
        assert_eq!(
            health_of(&rejected, "nc").status,
            super::CollectionStatus::Failed
        );
        assert!(rejected.nowcast_dependency_updates.is_empty());
        let mut wrong = configs.clone();
        wrong[1].apis.clear();
        let rejected = load_with_reuse(&wrong, reuse_pool(&configs, &wrong, &second.engines_by_id));
        assert_eq!(
            health_of(&rejected, "nc").status,
            super::CollectionStatus::Failed
        );
        assert!(rejected.nowcast_dependency_updates.is_empty());
        assert!(
            engine.has_data(),
            "staging invalid loads must not touch the live engine"
        );
    }

    #[test]
    fn reusable_collections_diff_rules() {
        let radar = tm35_source_collection("radar");
        let built = load_with_reuse(std::slice::from_ref(&radar), super::EngineReuse::default());
        let handle = built
            .engines_by_id
            .get("radar")
            .expect("live engine")
            .clone();

        let old: HashMap<String, CollectionConfig> =
            [("radar".to_string(), radar.clone())].into_iter().collect();
        let live_of = |ids: &[&str]| -> HashMap<String, super::EngineHandle> {
            ids.iter()
                .map(|id| (id.to_string(), handle.clone()))
                .collect()
        };

        // Unchanged + live → reusable.
        let r =
            super::reusable_collections(&old, std::slice::from_ref(&radar), &live_of(&["radar"]));
        assert!(r.contains("radar"));

        // Unchanged but NOT live (previous build failed) → rebuild.
        let r = super::reusable_collections(&old, std::slice::from_ref(&radar), &live_of(&[]));
        assert!(r.is_empty());

        // Changed config → rebuild.
        let mut changed = radar.clone();
        changed.title = "renamed".to_string();
        let r = super::reusable_collections(&old, &[changed], &live_of(&["radar"]));
        assert!(r.is_empty());

        // Added collection (no old entry) → build.
        let added = tm35_source_collection("radar2");
        let r = super::reusable_collections(&old, &[added], &live_of(&["radar", "radar2"]));
        assert!(r.is_empty());

        // csv/geojson never reuse: no poll loop keeps their data fresh.
        let mut csv = nowcast_test_collection("obs", "csv", None);
        csv.apis = vec!["edr".to_string()];
        let old_csv: HashMap<String, CollectionConfig> =
            [("obs".to_string(), csv.clone())].into_iter().collect();
        let r = super::reusable_collections(&old_csv, &[csv], &live_of(&["obs"]));
        assert!(r.is_empty());

        // Auxiliary rebuilds do not disqualify reuse; load revalidates their shape.
        let mut nc = nowcast_test_collection("nc", "nowcast", Some("radar"));
        if let Some(n) = nc.nowcast.as_mut() {
            n.lightning_source = Some("lightning".to_string());
        }
        let mut lightning = nowcast_test_collection("lightning", "postgis", None);
        lightning.apis = vec!["edr".to_string()];
        let old: HashMap<String, CollectionConfig> = [
            ("radar".to_string(), radar.clone()),
            ("lightning".to_string(), lightning.clone()),
            ("nc".to_string(), nc.clone()),
        ]
        .into_iter()
        .collect();
        let new = vec![radar.clone(), lightning.clone(), nc.clone()];
        let r = super::reusable_collections(&old, &new, &live_of(&["radar", "lightning", "nc"]));
        assert!(r.contains("nc"), "all deps unchanged → nowcast reusable");
        // Lightning can be rebuilt and rebound; missing/wrong-shaped new sources
        // still fail validation in the loader (tested below).
        let r = super::reusable_collections(&old, &new, &live_of(&["radar", "nc"]));
        assert!(r.contains("nc"));
        assert!(r.contains("radar"));

        // Rebuilt impact collections stage a new reference without discarding
        // forecast runs or cell history.
        let mut nc_impact = nowcast_test_collection("nci", "nowcast", Some("radar"));
        if let Some(n) = nc_impact.nowcast.as_mut() {
            n.impact_source = Some("areas".to_string());
        }
        let mut areas = nowcast_test_collection("areas", "postgis", None);
        areas.apis = vec!["features".to_string()];
        let old: HashMap<String, CollectionConfig> = [
            ("radar".to_string(), radar.clone()),
            ("areas".to_string(), areas.clone()),
            ("nci".to_string(), nc_impact.clone()),
        ]
        .into_iter()
        .collect();
        let new = vec![radar.clone(), areas.clone(), nc_impact.clone()];
        let r = super::reusable_collections(&old, &new, &live_of(&["radar", "areas", "nci"]));
        assert!(r.contains("nci"), "all deps unchanged → nowcast reusable");
        let r = super::reusable_collections(&old, &new, &live_of(&["radar", "nci"]));
        assert!(
            r.contains("nci"),
            "impact source can be rebuilt and rebound"
        );

        // GeoJSON itself still rebuilds to reread the file. Its nowcast now
        // retains serving history and adopts the refreshed areas next generation.
        let mut geo_areas = nowcast_test_collection("areas", "geojson", None);
        geo_areas.apis = vec!["features".to_string()];
        let old: HashMap<String, CollectionConfig> = [
            ("radar".to_string(), radar.clone()),
            ("areas".to_string(), geo_areas.clone()),
            ("nci".to_string(), nc_impact.clone()),
        ]
        .into_iter()
        .collect();
        let new = vec![radar.clone(), geo_areas, nc_impact.clone()];
        let r = super::reusable_collections(&old, &new, &live_of(&["radar", "areas", "nci"]));
        assert!(
            r.contains("nci"),
            "a geojson impact source must not discard nowcast history"
        );
    }

    #[test]
    fn nowcast_missing_impact_source_fails_that_collection() {
        // Same safety property as lightning_source: an impact_source naming
        // no Features collection fails the nowcast at load rather than
        // silently serving cells with an inert `impact` ranking term.
        let mut nc = nowcast_test_collection("nc", "nowcast", Some("radar"));
        nc.nowcast.as_mut().unwrap().impact_source = Some("no-such-areas".into());
        let result = super::load_collections(
            &ds_render::StyleContext::with_builtins(),
            &[tm35_source_collection("radar"), nc],
            &[],
            "http://x",
            Default::default(),
            &Default::default(),
            crate::memory_caches::RenderCacheSizes::mb(
                0,
                ds_core::config::DEFAULT_RENDERED_CACHE_MB,
            ),
            super::ReusableCaches::default(),
            super::EngineReuse::default(),
        );
        let h = health_of(&result, "nc");
        assert_eq!(h.status, super::CollectionStatus::Failed);
        assert!(
            h.error.as_deref().unwrap_or("").contains("impact_source"),
            "error should name the missing impact source: {:?}",
            h.error
        );
        assert!(!result.wms_state.engines.contains_key("nc"));
        assert!(result.wms_state.engines.contains_key("radar"));
    }

    #[test]
    fn nowcast_impact_source_resolution_is_declaration_order_independent() {
        // Regression guard for the ordering bug: nowcast engines are
        // themselves FeatureEngines inserted DURING the second pass, so
        // resolving against the live map made this succeed or fail purely on
        // which collection was declared first. Both orders must now agree.
        let build = |nowcast_first: bool| {
            let mut nc = nowcast_test_collection("nc", "nowcast", Some("radar"));
            nc.nowcast.as_mut().unwrap().impact_source = Some("other-nc".into());
            let other = nowcast_test_collection("other-nc", "nowcast", Some("radar"));
            let radar = tm35_source_collection("radar");
            let collections = if nowcast_first {
                vec![radar, nc, other]
            } else {
                vec![radar, other, nc]
            };
            let result = super::load_collections(
                &ds_render::StyleContext::with_builtins(),
                &collections,
                &[],
                "http://x",
                Default::default(),
                &Default::default(),
                crate::memory_caches::RenderCacheSizes::mb(
                    0,
                    ds_core::config::DEFAULT_RENDERED_CACHE_MB,
                ),
                super::ReusableCaches::default(),
                super::EngineReuse::default(),
            );
            health_of(&result, "nc").status
        };
        assert_eq!(
            build(true),
            build(false),
            "impact_source resolution must not depend on config declaration order"
        );
        // And a nowcast is never a valid impact source: cells are points.
        assert_eq!(build(true), super::CollectionStatus::Failed);
    }

    // (The maybe_wrap_integer_lut (#207) unit tests moved with the function
    // into ds-render — see crates/render/src/style.rs.)

    #[test]
    fn accepts_typical_uuid() {
        assert!(is_safe_request_id("550e8400-e29b-41d4-a716-446655440000"));
    }

    #[test]
    fn accepts_alphanumeric_with_underscores() {
        assert!(is_safe_request_id("trace_12345"));
        assert!(is_safe_request_id("req-abc-xyz"));
    }

    #[test]
    fn rejects_empty() {
        assert!(!is_safe_request_id(""));
    }

    #[test]
    fn rejects_newlines_and_control_chars() {
        // Prevents log forgery via CRLF injection.
        assert!(!is_safe_request_id("abc\ndef"));
        assert!(!is_safe_request_id("abc\rdef"));
        assert!(!is_safe_request_id("abc\tdef"));
        assert!(!is_safe_request_id("abc\x00def"));
    }

    #[test]
    fn rejects_oversized_ids() {
        let huge = "a".repeat(256);
        assert!(!is_safe_request_id(&huge));
    }

    // --- request log: user_agent / referer (#995) ---

    /// An in-memory log sink for a JSON `fmt` subscriber.
    #[derive(Clone, Default)]
    struct CapturedLog(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for CapturedLog {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturedLog {
        type Writer = Self;
        fn make_writer(&'a self) -> Self {
            self.clone()
        }
    }

    /// Installs a global subscriber that enables nothing, once.
    ///
    /// tracing decides whether an event is wanted once per callsite, when a
    /// thread first reaches it. While the process has one subscriber it asks
    /// only that thread's default, so a test with none reaching a callsite first
    /// during a capture on another thread turns the callsite off for the
    /// capture. With two it asks them all. This subscriber is that second one
    /// for good (as `ds-storage`'s `JsonLog`, #1414).
    fn install_second_subscriber() {
        static INSTALLED: std::sync::Once = std::sync::Once::new();
        INSTALLED.call_once(|| {
            tracing::subscriber::set_global_default(
                tracing_subscriber::fmt()
                    .with_max_level(tracing::level_filters::LevelFilter::OFF)
                    .finish(),
            )
            .expect("nothing else sets a global subscriber in these tests");
        });
    }

    /// The status `app` answers `request` with, and what a `fmt` subscriber
    /// writes meanwhile: JSON as production's `LOG_FORMAT=json` emits it, or
    /// the default text format without colours. The subscriber is the
    /// thread's default, and the current-thread test runtime keeps the
    /// whole request on this thread.
    async fn served_log(
        app: axum::Router,
        request: axum::http::Request<axum::body::Body>,
        json: bool,
    ) -> (axum::http::StatusCode, String) {
        use tower::ServiceExt;
        install_second_subscriber();
        let logs = CapturedLog::default();
        let builder = tracing_subscriber::fmt().with_writer(logs.clone());
        let _guard = if json {
            tracing::subscriber::set_default(builder.json().flatten_event(true).finish())
        } else {
            tracing::subscriber::set_default(builder.with_ansi(false).finish())
        };
        let status = app.oneshot(request).await.unwrap().status();
        let bytes = logs.0.lock().unwrap().clone();
        (status, String::from_utf8(bytes).unwrap())
    }

    /// The one `request` line of a JSON log.
    fn the_request_line(log: &str) -> serde_json::Value {
        let lines: Vec<serde_json::Value> = log
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .filter(|line: &serde_json::Value| line["message"] == "request")
            .collect();
        assert_eq!(lines.len(), 1, "one request line: {lines:?}");
        lines.into_iter().next().unwrap()
    }

    /// The `request` log line `request_logging_middleware` writes for
    /// `headers`, as the JSON object production's `LOG_FORMAT=json` emits.
    async fn request_log_line(headers: &[(&str, &[u8])]) -> serde_json::Value {
        let app = axum::Router::new()
            .route(
                "/edr/collections/{id}/position",
                axum::routing::get(|| async { "ok" }),
            )
            .layer(axum::middleware::from_fn(super::request_logging_middleware));
        let mut request = axum::http::Request::builder().uri("/edr/collections/obs/position");
        for (name, value) in headers {
            request = request.header(*name, axum::http::HeaderValue::from_bytes(value).unwrap());
        }
        let request = request.body(axum::body::Body::empty()).unwrap();
        let (status, log) = served_log(app, request, true).await;
        assert_eq!(status, axum::http::StatusCode::OK);
        the_request_line(&log)
    }

    /// A GET of `uri`.
    fn get(uri: &str) -> axum::http::Request<axum::body::Body> {
        axum::http::Request::builder()
            .uri(uri)
            .body(axum::body::Body::empty())
            .unwrap()
    }

    /// #586: a query string is logged whole up to 1 KiB, then cut on a char
    /// boundary and marked, whatever the client sends.
    #[test]
    fn a_long_query_is_cut_and_marked_in_the_request_log() {
        let logged = super::logged_query;
        assert_eq!(logged(None), "");
        let whole = "q".repeat(1024);
        assert_eq!(logged(Some(&whole)), whole);
        assert_eq!(logged(Some(&format!("{whole}q"))), format!("{whole}…"));
        // `ä` would straddle the bound.
        let cut = logged(Some(&format!("{}ä", "q".repeat(1023))));
        assert_eq!(cut, format!("{}…", "q".repeat(1023)));
    }

    /// The request line holds the cut query, not the sent one.
    #[tokio::test]
    async fn the_request_log_bounds_the_query() {
        let coords = "1".repeat(5000);
        let uri = format!("/wms?coords={coords}");
        let (_, log) = served_log(answering_400_with("bad"), get(&uri), true).await;
        let query = the_request_line(&log)["query"].as_str().unwrap().to_owned();
        assert!(query.starts_with("coords=111") && query.ends_with('…'));
        assert_eq!(query.len(), 1024 + '…'.len_utf8());
        assert!(log.len() < 2000, "the query is nowhere else in the log");
    }

    /// A request no route matched logs `query_type` `unmatched`, the value
    /// its metrics `path` label has, whatever its path; the path itself
    /// stays in the line's `path`.
    #[tokio::test]
    async fn an_unmatched_path_logs_a_constant_query_type() {
        let app = axum::Router::new()
            .route(
                "/edr/collections/{id}/position",
                axum::routing::get(|| async { "ok" }),
            )
            .fallback(|| async { axum::http::StatusCode::NOT_FOUND })
            .layer(axum::middleware::from_fn(super::request_logging_middleware));
        let (status, log) = served_log(app, get("/edr/collections/obs/x7f3a9"), true).await;
        assert_eq!(status, axum::http::StatusCode::NOT_FOUND);
        let line = the_request_line(&log);
        assert_eq!(line["query_type"], "unmatched");
        assert_eq!(line["path"], "/edr/collections/obs/x7f3a9");
        assert_eq!(line["api"], "edr");
        assert_eq!(line["route"], "");
    }

    /// A router whose one route, `/wms`, answers 400 with `reason` as its
    /// `ErrorReason`, behind the request log.
    fn answering_400_with(reason: &'static str) -> axum::Router {
        axum::Router::new()
            .route(
                "/wms",
                axum::routing::get(move || async move {
                    (
                        axum::http::StatusCode::BAD_REQUEST,
                        axum::Extension(ds_core::error::ErrorReason(reason.to_string())),
                        "bad request",
                    )
                }),
            )
            .layer(axum::middleware::from_fn(super::request_logging_middleware))
    }

    /// An error reason can quote request input: the text log writes its
    /// control characters escaped, so the request stays one line and no
    /// escape sequence reaches a terminal.
    #[tokio::test]
    async fn the_text_log_escapes_control_characters_in_the_error_reason() {
        let reason = "OperationNotSupported: Unknown request a\r\nsecond line \u{1b}";
        let (status, log) = served_log(answering_400_with(reason), get("/wms"), false).await;
        assert_eq!(status, axum::http::StatusCode::BAD_REQUEST);
        assert_eq!(log.lines().count(), 1, "{log:?}");
        assert!(!log.contains('\u{1b}') && !log.contains('\r'), "{log:?}");
        assert!(
            log.contains(
                r#"error="OperationNotSupported: Unknown request a\r\nsecond line \u{1b}""#
            ),
            "{log:?}"
        );
    }

    /// The JSON log keeps the error reason as the text it is.
    #[tokio::test]
    async fn the_json_log_keeps_the_error_reason_as_plain_text() {
        let reason = "OperationNotSupported: Unknown request a\nsecond line";
        let (_, log) = served_log(answering_400_with(reason), get("/wms"), true).await;
        assert_eq!(the_request_line(&log)["error"], reason);
    }

    /// A request id may hold spaces: the text log quotes it, in the request
    /// span and in the request line, so its words never read as fields of
    /// their own. JSON keeps it as the text it is.
    #[tokio::test]
    async fn the_text_log_quotes_the_request_id() {
        const ID: &str = "abc status=500";
        let app = || {
            axum::Router::new()
                .route("/health", axum::routing::get(|| async { "ok" }))
                .layer(axum::middleware::from_fn(super::request_logging_middleware))
                .layer(axum::middleware::from_fn(super::correlation_id_middleware))
        };
        let with_id = || {
            axum::http::Request::builder()
                .uri("/health")
                .header("x-request-id", ID)
                .body(axum::body::Body::empty())
                .unwrap()
        };
        let (status, log) = served_log(app(), with_id(), false).await;
        assert_eq!(status, axum::http::StatusCode::OK);
        assert!(
            log.contains(r#"http_request{request_id="abc status=500"}"#),
            "{log:?}"
        );
        assert!(
            log.contains(r#" request_id="abc status=500" method=GET"#),
            "{log:?}"
        );
        assert!(!log.contains("request_id=abc"), "{log:?}");
        let (_, log) = served_log(app(), with_id(), true).await;
        assert_eq!(the_request_line(&log)["request_id"], ID);
    }

    #[tokio::test]
    async fn request_log_records_user_agent_and_referer() {
        let line = request_log_line(&[
            ("user-agent", b"Mozilla/5.0 (X11; Linux x86_64) test/1.0"),
            ("referer", b"https://example.org/preview/map"),
        ])
        .await;
        assert_eq!(
            line["user_agent"],
            "Mozilla/5.0 (X11; Linux x86_64) test/1.0"
        );
        assert_eq!(line["referer"], "https://example.org/preview/map");
        assert_eq!(line["collection"], "obs");
    }

    /// #995: the peer unless the trusted proxy names a client; a header no
    /// one trusts changes nothing, and no host part is kept.
    #[test]
    fn the_logged_client_is_the_trusted_proxys_or_the_peer() {
        use ds_core::proxy::TrustedProxyHeaders::{Off, XForwarded};
        let peer = Some("10.1.2.3".parse().unwrap());
        let headers = |value: Option<&str>| {
            let mut headers = axum::http::HeaderMap::new();
            if let Some(value) = value {
                headers.insert("x-forwarded-for", value.parse().unwrap());
            }
            headers
        };
        let network = super::request_client_network;
        let named = headers(Some("198.51.100.9, 203.0.113.77"));
        assert_eq!(network(Off, &named, peer), "10.1.2.0/24");
        assert_eq!(network(XForwarded, &named, peer), "203.0.113.0/24");
        assert_eq!(network(XForwarded, &headers(None), peer), "10.1.2.0/24");
        assert_eq!(network(XForwarded, &headers(Some("unknown")), peer), "");
    }

    /// The query string and fragment of the referring page can carry
    /// tokens: the log keeps the referer up to the first `?` or `#`.
    #[tokio::test]
    async fn request_log_strips_the_referer_query_and_fragment() {
        let line = request_log_line(&[(
            "referer",
            b"https://example.org/view?access_token=s3cret&x=1#state=abc",
        )])
        .await;
        assert_eq!(line["referer"], "https://example.org/view");
        let line = request_log_line(&[("referer", b"https://example.org/view#token=abc?x")]).await;
        assert_eq!(line["referer"], "https://example.org/view");
    }

    #[tokio::test]
    async fn request_log_truncates_long_header_values() {
        let long_ua = "a".repeat(1000);
        let long_referer = format!("https://example.org/{}?token=s3cret", "p".repeat(1000));
        let line = request_log_line(&[
            ("user-agent", long_ua.as_bytes()),
            ("referer", long_referer.as_bytes()),
        ])
        .await;
        assert_eq!(line["user_agent"], "a".repeat(super::MAX_LOGGED_HEADER_LEN));
        let referer = line["referer"].as_str().unwrap();
        assert_eq!(referer.len(), super::MAX_LOGGED_HEADER_LEN);
        assert!(referer.starts_with("https://example.org/ppp"), "{referer}");

        // A two-byte character straddling the limit is dropped whole, and
        // a byte that is not UTF-8 is logged as U+FFFD, not dropped.
        let mut ua = "a".repeat(super::MAX_LOGGED_HEADER_LEN - 1).into_bytes();
        ua.extend_from_slice("äbc".as_bytes());
        let line = request_log_line(&[("user-agent", &ua), ("referer", b"https://x/\xe4")]).await;
        assert_eq!(
            line["user_agent"],
            "a".repeat(super::MAX_LOGGED_HEADER_LEN - 1)
        );
        assert_eq!(line["referer"], "https://x/\u{FFFD}");
    }

    /// Absent headers log as empty strings, like `query` and `collection`
    /// when a request has none.
    #[tokio::test]
    async fn request_log_records_absent_headers_as_empty() {
        let line = request_log_line(&[]).await;
        assert_eq!(line["user_agent"], "");
        assert_eq!(line["referer"], "");
        assert_eq!(line["query"], "");
    }

    #[test]
    fn truncation_never_splits_a_character() {
        use super::truncate_on_char_boundary as cut;
        assert_eq!(cut("abc", 3), "abc");
        assert_eq!(cut("abcd", 3), "abc");
        // "€" is three bytes: a cut at byte 2 or 3 drops it whole.
        assert_eq!(cut("a€b", 2), "a");
        assert_eq!(cut("a€b", 3), "a");
        assert_eq!(cut("a€b", 4), "a€");
        assert_eq!(cut("", 0), "");
    }

    #[test]
    fn classifies_edr_position_query() {
        let (api, coll, qt) = classify_route(
            "/edr/collections/weather/position",
            Some("/edr/collections/{id}/position"),
        );
        assert_eq!(api, "edr");
        assert_eq!(coll, Some("weather"));
        assert_eq!(qt, "position");
    }

    #[test]
    fn classifies_features_item() {
        let (api, coll, qt) = classify_route(
            "/features/collections/roads/items/42",
            Some("/features/collections/{id}/items/{feature_id}"),
        );
        assert_eq!(api, "features");
        assert_eq!(coll, Some("roads"));
        assert_eq!(qt, "items");
    }

    #[test]
    fn classifies_tiles_get_tile() {
        let (api, coll, qt) = classify_route(
            "/tiles/collections/radar/tiles/WebMercatorQuad/5/10/20",
            Some(
                "/tiles/collections/{id}/tiles/{tileMatrixSetId}/{tileMatrix}/{tileRow}/{tileCol}",
            ),
        );
        assert_eq!(api, "tiles");
        assert_eq!(coll, Some("radar"));
        assert_eq!(qt, "tiles");
    }

    #[test]
    fn classifies_maps_get_map() {
        let (api, coll, qt) = classify_route(
            "/maps/collections/radar/map",
            Some("/maps/collections/{id}/map"),
        );
        assert_eq!(api, "maps");
        assert_eq!(coll, Some("radar"));
        assert_eq!(qt, "map");
    }

    #[test]
    fn classifies_wms_root() {
        let (api, coll, qt) = classify_route("/wms", Some("/wms"));
        assert_eq!(api, "wms");
        assert_eq!(coll, None);
        assert_eq!(qt, "wms");
    }

    #[test]
    fn classifies_health() {
        let (api, coll, qt) = classify_route("/health", Some("/health"));
        assert_eq!(api, "");
        assert_eq!(coll, None);
        assert_eq!(qt, "health");
    }

    /// Without a template the path names the API and collection, but the
    /// query type is the constant `unmatched`, never a segment of the path.
    #[test]
    fn classifies_unmatched_fallback() {
        let (api, coll, qt) = classify_route("/edr/collections/weather/position", None);
        assert_eq!(api, "edr");
        assert_eq!(coll, Some("weather"));
        assert_eq!(qt, "unmatched");
        assert_eq!(classify_route("/x7f3a9", None).2, "unmatched");
        // The MCP endpoint's fallback keeps its name, only on its own path.
        assert_eq!(classify_route("/mcp", None), ("", None, "mcp"));
        assert_eq!(classify_route("/mcp/x7f3a9", None).2, "unmatched");
    }

    /// The `method` label is a standard method's name, else `OTHER`: a
    /// request with an extension method adds no label value of its own.
    #[tokio::test]
    async fn metrics_label_an_extension_method_other() {
        use prometheus::core::Collector;
        use tower::ServiceExt;
        const PATH: &str = "/method-label-test";
        let app = axum::Router::new()
            .route(PATH, axum::routing::any(|| async { "ok" }))
            .layer(axum::middleware::from_fn(super::metrics_middleware));
        let other = super::HTTP_REQUESTS_TOTAL.with_label_values(&["OTHER", PATH, "200", ""]);
        let delete = super::HTTP_REQUESTS_TOTAL.with_label_values(&["DELETE", PATH, "200", ""]);
        let (other_before, delete_before) = (other.get(), delete.get());
        for method in ["XLABELTEST", "DELETE"] {
            let request = axum::http::Request::builder()
                .method(method)
                .uri(PATH)
                .body(axum::body::Body::empty())
                .unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), axum::http::StatusCode::OK, "{method}");
        }
        assert_eq!(other.get(), other_before + 1);
        assert_eq!(delete.get(), delete_before + 1);
        let families = [
            super::HTTP_REQUESTS_TOTAL.collect(),
            super::HTTP_REQUEST_DURATION.collect(),
            super::HTTP_RESPONSE_BYTES.collect(),
        ];
        for family in families.iter().flatten() {
            for metric in family.get_metric() {
                for label in metric.get_label() {
                    assert!(
                        !(label.name() == "method" && label.value() == "XLABELTEST"),
                        "{} has a series for an extension method",
                        family.name()
                    );
                }
            }
        }
    }

    /// A WARN-level-and-up text log of what `f` writes, and its result.
    fn logged_while<T>(f: impl FnOnce() -> T) -> (T, String) {
        install_second_subscriber();
        let logs = CapturedLog::default();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .with_writer(logs.clone())
            .finish();
        let value = tracing::subscriber::with_default(subscriber, f);
        let text = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
        (value, text)
    }

    /// A callsite another thread, with no subscriber, reaches first during a
    /// capture is still captured, by both helpers.
    #[tokio::test]
    async fn a_callsite_another_thread_reaches_first_is_captured() {
        fn sync() {
            tracing::warn!("reached");
        }
        let ((), log) = logged_while(|| {
            std::thread::spawn(sync).join().unwrap();
            sync();
        });
        assert_eq!(log.matches("reached").count(), 1, "{log}");

        fn served() {
            tracing::info!("reached");
        }
        let app = axum::Router::new().route(
            "/",
            axum::routing::get(|| async {
                std::thread::spawn(served).join().unwrap();
                served();
            }),
        );
        let (_, log) = served_log(app, get("/"), false).await;
        assert_eq!(log.matches("reached").count(), 1, "{log}");
    }

    /// An empty or whitespace-only admin token setting counts as unset,
    /// with a WARN naming it: an empty `ADMIN_TOKEN` defers to the config's,
    /// as an unset one does. A set token is trimmed, as the MCP token is.
    #[test]
    fn an_empty_admin_token_setting_counts_as_unset() {
        use super::resolve_admin_token as resolve;
        let (token, log) = logged_while(|| resolve(Some(""), None));
        assert_eq!(token, None);
        assert!(log.contains("WARN"), "{log}");
        assert!(log.contains("ADMIN_TOKEN is set but empty"), "{log}");
        let (token, log) = logged_while(|| resolve(Some(" \n"), Some("from-config")));
        assert_eq!(token.as_deref(), Some("from-config"));
        assert!(log.contains("ADMIN_TOKEN is set but empty"), "{log}");
        let (token, log) = logged_while(|| resolve(None, Some("\t ")));
        assert_eq!(token, None);
        assert!(
            log.contains("[server] admin_token is set but empty"),
            "{log}"
        );
        let (token, log) = logged_while(|| resolve(Some("s3cret\n"), Some("from-config")));
        assert_eq!(token.as_deref(), Some("s3cret"));
        assert!(log.is_empty(), "{log}");
        assert_eq!(logged_while(|| resolve(None, None)), (None, String::new()));
    }

    /// The admin guard treats an empty or whitespace-only token as none,
    /// whatever built the state: every request is a 403, as with no token,
    /// and no `Authorization` value authenticates.
    #[tokio::test]
    async fn an_empty_admin_token_authenticates_nothing() {
        use axum::http::{header::AUTHORIZATION, HeaderMap, HeaderValue, StatusCode};
        use axum::response::IntoResponse;
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            "[server]\nhost = \"127.0.0.1\"\nport = 8000\n",
        )
        .unwrap();
        let mut state = crate::watcher::tests::build_state(&config_path);
        let refusal = |state: &super::ServerState, authorization: Option<&str>| {
            let mut headers = HeaderMap::new();
            if let Some(value) = authorization {
                headers.insert(AUTHORIZATION, HeaderValue::from_str(value).unwrap());
            }
            super::require_admin_token(state, &headers)
                .err()
                .map(|refusal| refusal.into_response().status())
        };
        for token in ["", "   "] {
            Arc::get_mut(&mut state).unwrap().admin_token = Some(token.into());
            for presented in [None, Some("Bearer "), Some("Bearer    "), Some("Bearer x")] {
                assert_eq!(
                    refusal(&state, presented),
                    Some(StatusCode::FORBIDDEN),
                    "token {token:?}, presented {presented:?}"
                );
            }
        }
        Arc::get_mut(&mut state).unwrap().admin_token = Some("s3cret".into());
        assert_eq!(refusal(&state, Some("Bearer s3cret")), None);
        for near in ["Bearer s3cre", "Bearer s3crett", "Bearer S3CRET"] {
            assert_eq!(
                refusal(&state, Some(near)),
                Some(StatusCode::UNAUTHORIZED),
                "{near}"
            );
        }
        assert_eq!(
            refusal(&state, Some("Bearer ")),
            Some(StatusCode::UNAUTHORIZED)
        );
        assert_eq!(refusal(&state, None), Some(StatusCode::UNAUTHORIZED));
    }

    /// Failed admin attempts spend a budget (#1609): past it they are 429
    /// with `Retry-After`, on every admin endpoint, while the right token is
    /// still accepted; the next window answers 401 again. The metric counts
    /// both refusals.
    #[tokio::test]
    async fn failed_admin_attempts_are_rate_limited() {
        use axum::http::{header, StatusCode};
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            "[server]\nhost = \"127.0.0.1\"\nport = 8000\n",
        )
        .unwrap();
        let mut state = crate::watcher::tests::build_state(&config_path);
        Arc::get_mut(&mut state).unwrap().admin_token = Some("s3cret".into());
        let call = |token: Option<&'static str>| {
            let mut headers = axum::http::HeaderMap::new();
            if let Some(token) = token {
                headers.insert(
                    header::AUTHORIZATION,
                    format!("Bearer {token}").parse().unwrap(),
                );
            }
            crate::cache_plan::handler(axum::extract::State(state.clone()), headers)
        };
        // Other tests of this process fail admin requests too: at least.
        let counted = |outcome| {
            super::ADMIN_AUTH_FAILURES
                .with_label_values(&[outcome])
                .get()
        };
        let before = (counted("unauthorized"), counted("rate_limited"));
        tokio::time::pause();

        let budget = api_mcp::auth::FAILED_AUTH_PER_MIN;
        for i in 0..budget {
            // The right token spends nothing.
            assert_eq!(call(Some("s3cret")).await.status(), StatusCode::OK);
            let token = (i % 2 == 0).then_some("wrong");
            assert_eq!(call(token).await.status(), StatusCode::UNAUTHORIZED);
        }
        for token in [Some("wrong"), None] {
            let refused = call(token).await;
            assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
            let retry_after = &refused.headers()[header::RETRY_AFTER];
            assert_eq!(retry_after, "60");
        }
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(header::AUTHORIZATION, "Bearer wrong".parse().unwrap());
        let reload = super::reload_handler(axum::extract::State(state.clone()), headers).await;
        assert_eq!(reload.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(call(Some("s3cret")).await.status(), StatusCode::OK);
        assert!(counted("unauthorized") >= before.0 + budget);
        assert!(counted("rate_limited") >= before.1 + 3);

        tokio::time::advance(std::time::Duration::from_secs(60)).await;
        assert_eq!(call(Some("wrong")).await.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(call(Some("s3cret")).await.status(), StatusCode::OK);
    }

    /// The load log names a collection's source without its credentials or
    /// signature (#1609), and so does everything the failed load logs.
    #[test]
    fn a_collections_load_log_has_no_url_secrets() {
        let logs = CapturedLog::default();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(logs.clone())
            .finish();
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            "[server]\nhost = \"127.0.0.1\"\nport = 8000\n\
             [[collections]]\nid = \"signed\"\ntitle = \"t\"\ndescription = \"d\"\n\
             data_path = \"https://user:hunter2@files.invalid:8443/obs.csv?sig=hunter2\"\n\
             [[collections]]\nid = \"feed\"\ntitle = \"t\"\ndescription = \"d\"\n\
             engine_type = \"cap\"\napis = [\"features\"]\n[collections.cap]\n\
             feed_url = \"https://user:hunter2@files.invalid/atom?sig=hunter2\"\n\
             feed_allowlist = [\"https://user:hunter2@files.invalid/cap/\"]\n\
             [[collections]]\nid = \"items\"\ntitle = \"t\"\ndescription = \"d\"\n\
             engine_type = \"geotiff\"\napis = [\"maps\"]\n[collections.geotiff]\n\
             parameter = \"p\"\nunit = \"1\"\n\
             stac_url = \"https://user:hunter2@files.invalid/items?sig=hunter2\"\n\
             [[collections]]\nid = \"objects\"\ntitle = \"t\"\ndescription = \"d\"\n\
             engine_type = \"zarr\"\napis = [\"maps\"]\n[collections.zarr]\n\
             data_path = \"https://user:hunter2@files.invalid/a.zarr?sig=hunter2\"\n",
        )
        .unwrap();
        tracing::subscriber::with_default(subscriber, || {
            crate::watcher::tests::build_state(&config_path)
        });
        let log = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
        assert!(
            log.contains("'signed' (csv) from https://files.invalid:8443/obs.csv"),
            "{log}"
        );
        for id in ["feed", "items", "objects"] {
            assert!(log.contains(id), "nothing logged of '{id}': {log}");
        }
        assert!(!log.contains("hunter2"), "{log}");
    }

    /// Shared-root routes (#789) carry no API segment: metrics label them
    /// with the API their router tagged the response with; per-API routes
    /// keep their mount's API.
    #[tokio::test]
    async fn metrics_label_requests_with_the_serving_api() {
        use tower::ServiceExt;
        let handler = axum::routing::get(|| async { "ok" });
        let app = api_common::tag_api_kind(
            axum::Router::new().route("/collections/{id}/map", handler.clone()),
            "maps",
        )
        .route("/tiles/collections/{id}/tiles", handler)
        .layer(axum::middleware::from_fn(super::metrics_middleware));
        for (uri, template, api) in [
            ("/collections/radar/map", "/collections/{id}/map", "maps"),
            (
                "/tiles/collections/radar/tiles",
                "/tiles/collections/{id}/tiles",
                "tiles",
            ),
        ] {
            let counter =
                super::HTTP_REQUESTS_TOTAL.with_label_values(&["GET", template, "200", api]);
            let before = counter.get();
            let request = axum::http::Request::builder()
                .uri(uri)
                .body(axum::body::Body::empty())
                .unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), axum::http::StatusCode::OK);
            assert_eq!(counter.get(), before + 1, "{uri}");
        }
    }

    /// A panicking handler answers the generic 500 and is counted, instead
    /// of dropping the connection unseen (#1500 M5); the panic message
    /// stays out of the body, and the response still carries its request id.
    #[tokio::test]
    async fn a_handler_panic_is_a_counted_generic_500() {
        use tower::ServiceExt;
        let template = "/edr/collections/{id}/position";
        let app = super::with_request_layers(axum::Router::new().route(
            template,
            axum::routing::get(|| async {
                if true {
                    panic!("internal detail /data/secret.grib2");
                }
                "unreachable"
            }),
        ));
        let counter =
            super::HTTP_REQUESTS_TOTAL.with_label_values(&["GET", template, "500", "edr"]);
        let before = counter.get();
        let request = axum::http::Request::builder()
            .uri("/edr/collections/boom/position")
            .body(axum::body::Body::empty())
            .unwrap();
        let response = app.oneshot(request).await.unwrap();
        assert_eq!(
            response.status(),
            axum::http::StatusCode::INTERNAL_SERVER_ERROR
        );
        assert!(response.headers().contains_key("x-request-id"));
        assert_eq!(counter.get(), before + 1);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            body,
            serde_json::json!({"code": "ServerError", "description": "Internal server error"})
        );
    }

    /// `(api, outcome, sample count)` of each `render_duration_seconds`
    /// series of `collection`, sorted. Reads the family without creating
    /// series, so it can observe their removal.
    fn render_series(collection: &str) -> Vec<(String, String, u64)> {
        use prometheus::core::Collector;
        let mut series = Vec::new();
        for family in super::RENDER_DURATION.collect() {
            for metric in family.get_metric() {
                let label = |name: &str| {
                    let pair = metric.get_label().iter().find(|l| l.name() == name);
                    pair.map_or(String::new(), |l| l.value().to_string())
                };
                if label("collection") == collection {
                    let count = metric.get_histogram().get_sample_count();
                    series.push((label("api"), label("outcome"), count));
                }
            }
        }
        series.sort();
        series
    }

    /// `(phase, sample count)` of each `render_phase_seconds` series of
    /// `api`, sorted.
    fn phase_series(api: &str) -> Vec<(String, u64)> {
        use prometheus::core::Collector;
        let mut series = Vec::new();
        for family in super::RENDER_PHASE.collect() {
            for metric in family.get_metric() {
                let label = |name: &str| {
                    let pair = metric.get_label().iter().find(|l| l.name() == name);
                    pair.map_or(String::new(), |l| l.value().to_string())
                };
                if label("api") == api {
                    let count = metric.get_histogram().get_sample_count();
                    series.push((label("phase"), count));
                }
            }
        }
        series.sort();
        series
    }

    /// The phases a raster handler measured reach `render_phase_seconds`
    /// through the metrics middleware (#147): one sample per phase the render
    /// ran, in seconds, none for a phase it skipped and none for a hit.
    #[tokio::test]
    async fn render_phases_are_exported_per_api_and_phase() {
        use ds_executor::{
            RenderOutcome, RenderPhase, RenderPhases, RenderTiming, RenderedImage, ViewTiles,
        };
        use std::time::{Duration, Instant};
        use tower::ServiceExt;
        // Its own `api` value keeps these series apart from real renders.
        const API: &str = "render-phase-test";
        let cold = axum::routing::get(|| async {
            let mut phases = RenderPhases::default();
            phases.add(RenderPhase::Queue, Duration::from_millis(2));
            phases.add(RenderPhase::Engine, Duration::from_millis(30));
            phases.add(RenderPhase::Colorize, Duration::from_millis(3));
            // A format no encoder names keeps these series apart too.
            let image = RenderedImage {
                format: "render-image-test",
                width: 1920,
                height: 1080,
            };
            phases.add_image(
                image,
                Some(Duration::from_millis(1)),
                Duration::from_millis(4),
            );
            phases.add_view_tiles(ViewTiles {
                cached: 30,
                colorized: 5,
                empty: 0,
            });
            let timing = RenderTiming::since("radar", RenderOutcome::Cold, Instant::now());
            (axum::Extension(timing.with_phases(phases)), "cold")
        });
        let hit = axum::routing::get(|| async {
            let timing = RenderTiming::since("radar", RenderOutcome::Hit, Instant::now());
            (axum::Extension(timing), "hit")
        });
        let app = api_common::tag_api_kind(
            axum::Router::new().route("/cold", cold).route("/hit", hit),
            API,
        )
        .layer(axum::middleware::from_fn(super::metrics_middleware));
        for uri in ["/cold", "/hit", "/hit"] {
            let request = axum::http::Request::builder()
                .uri(uri)
                .body(axum::body::Body::empty())
                .unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), axum::http::StatusCode::OK);
        }
        let phases = |counts: &[(&str, u64)]| -> Vec<(String, u64)> {
            counts.iter().map(|&(p, n)| (p.into(), n)).collect()
        };
        assert_eq!(
            phase_series(API),
            phases(&[
                ("colorize", 1),
                ("encode", 1),
                ("engine", 1),
                ("palette", 1),
                ("queue", 1)
            ])
        );
        // The image phases, by format and size class; never queue or engine.
        for (phase, count) in [
            ("queue", 0),
            ("engine", 0),
            ("colorize", 1),
            ("palette", 1),
            ("encode", 1),
        ] {
            let labels = [phase, "render-image-test", "1-2.5"];
            let series = super::RENDER_IMAGE.with_label_values(&labels);
            assert_eq!(series.get_sample_count(), count, "{phase}");
        }
        // One sample per source, a zero included; other tests may add to
        // these series.
        for (source, sum) in [("cached", 30.0), ("colorized", 5.0), ("empty", 0.0)] {
            let series = super::WMS_VIEW_TILES.with_label_values(&[source]);
            assert!(series.get_sample_count() >= 1, "{source}");
            assert!(series.get_sample_sum() >= sum, "{source}");
        }
        let engine = super::RENDER_PHASE.with_label_values(&[API, "engine"]);
        assert!((engine.get_sample_sum() - 0.030).abs() < 1e-9);
    }

    /// Immediate sheds and deadline expiries are told apart (#147): memory
    /// rejections by `reason`, deadline expiries by `stage`, each family one
    /// set of labelled series with no unlabelled leftover. So are the PVOL
    /// pixel reads that fail their request (#1046).
    #[test]
    fn render_rejections_are_attributed_by_reason_and_stage() {
        std::sync::LazyLock::force(&super::RENDER_DEADLINES);
        std::sync::LazyLock::force(&super::RENDER_MEMORY_REJECTED);
        std::sync::LazyLock::force(&super::PVOL_PIXEL_READ_ABORTS);
        use super::Encoder as _;
        let mut text = Vec::new();
        super::TextEncoder::new()
            .encode(&super::REGISTRY.gather(), &mut text)
            .unwrap();
        let text = String::from_utf8(text).unwrap();
        for (family, label, values) in [
            (
                "render_deadline_exceeded_total",
                "stage",
                ["queue", "render"],
            ),
            (
                "render_budget_rejected_total",
                "reason",
                ["oversize", "deadline"],
            ),
            (
                "pvol_pixel_read_aborts_total",
                "reason",
                ["deadline", "storage"],
            ),
        ] {
            for value in values {
                let series = format!("{family}{{{label}=\"{value}\"}} ");
                assert!(text.lines().any(|l| l.starts_with(&series)), "{series}");
            }
            let bare = format!("{family} ");
            assert!(!text.lines().any(|l| l.starts_with(&bare)), "{family}");
            let kind = format!("# TYPE {family} counter");
            assert_eq!(text.lines().filter(|l| *l == kind).count(), 1, "{family}");
        }
    }

    /// Render latency end to end (#466): the metrics middleware records the
    /// WMS handler's timing under the collection's registry id, split into a
    /// cold render and a hit, and a reload that removes a collection drops
    /// its series while a kept collection's survive (#446).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn render_latency_is_labelled_per_collection_and_pruned_on_removal() {
        use tower::ServiceExt;
        let fixture = concat!(env!("CARGO_MANIFEST_DIR"), "/../../testdata/radar-tm35fin");
        let collection = |id: &str| {
            format!(
                "[[collections]]\nid = \"{id}\"\ntitle = \"{id}\"\ndescription = \"{id}\"\n\
                 data_path = \"{fixture}\"\nengine_type = \"geotiff\"\napis = [\"wms\"]\n\
                 [collections.geotiff]\nfilename_template = \"radar_tm35_%Y%m%dT%H%MZ.tif\"\n\
                 parameter = \"reflectivity\"\nunit = \"dBZ\"\n"
            )
        };
        let (kept, gone) = ("render-latency-kept", "render-latency-gone");
        let server = "[server]\nhost = \"127.0.0.1\"\nport = 8000\n";
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        let both = format!("{server}{}{}", collection(kept), collection(gone));
        std::fs::write(&config_path, both).unwrap();
        let state = crate::watcher::tests::build_state(&config_path);
        let app = axum::Router::new()
            .nest("/wms", api_wms::router(state.wms.clone()))
            .layer(axum::middleware::from_fn(super::metrics_middleware));

        let series = |outcomes: &[(&str, u64)]| -> Vec<(String, String, u64)> {
            outcomes
                .iter()
                .map(|&(outcome, n)| ("wms".into(), outcome.into(), n))
                .collect()
        };
        for id in [kept, gone] {
            for _ in 0..2 {
                let uri = format!(
                    "/wms?SERVICE=WMS&REQUEST=GetMap&VERSION=1.3.0&LAYERS={id}&STYLES=\
                     &FORMAT=image/png&CRS=CRS:84&BBOX=20,60,30,70&WIDTH=64&HEIGHT=64"
                );
                let request = axum::http::Request::builder()
                    .uri(uri)
                    .body(axum::body::Body::empty())
                    .unwrap();
                let response = app.clone().oneshot(request).await.unwrap();
                assert_eq!(response.status(), axum::http::StatusCode::OK);
            }
            assert_eq!(
                render_series(id),
                series(&[("cold", 1), ("hit", 1)]),
                "{id}"
            );
        }
        // The two cold direct renders' phases (#147); the hits ran none.
        let phases = phase_series("wms");
        let phases: Vec<_> = phases.iter().map(|(p, n)| (p.as_str(), *n)).collect();
        let ran = ["colorize", "encode", "engine", "palette", "queue"];
        assert_eq!(phases, ran.map(|phase| (phase, 2)));

        std::fs::write(&config_path, format!("{server}{}", collection(kept))).unwrap();
        super::do_reload(&state).unwrap();
        assert_eq!(render_series(gone), series(&[]), "removed collection");
        assert_eq!(render_series(kept), series(&[("cold", 1), ("hit", 1)]));
    }

    /// `(reason, count)` of each `wms_error_tiles_total` series of
    /// `collection`, sorted, read without creating series.
    fn error_tile_series(collection: &str) -> Vec<(String, u64)> {
        use prometheus::core::Collector;
        let mut series = Vec::new();
        for family in super::WMS_ERROR_TILES.collect() {
            for metric in family.get_metric() {
                let label = |name: &str| {
                    let pair = metric.get_label().iter().find(|l| l.name() == name);
                    pair.map_or(String::new(), |l| l.value().to_string())
                };
                if label("collection") == collection {
                    series.push((label("reason"), metric.get_counter().get_value() as u64));
                }
            }
        }
        series.sort();
        series
    }

    /// WMS error tiles (#1375): the metrics middleware counts the
    /// `api_wms::ErrorTile` a GetMap attaches to its 200, by collection and
    /// reason, and a reload that removes a WMS collection drops its series
    /// while a kept collection's survive.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn wms_error_tiles_are_counted_and_pruned_on_removal() {
        use tower::ServiceExt;
        let fixture = concat!(env!("CARGO_MANIFEST_DIR"), "/../../testdata/radar-tm35fin");
        let collection = |id: &str| {
            format!(
                "[[collections]]\nid = \"{id}\"\ntitle = \"{id}\"\ndescription = \"{id}\"\n\
                 data_path = \"{fixture}\"\nengine_type = \"geotiff\"\napis = [\"wms\"]\n\
                 [collections.geotiff]\nfilename_template = \"radar_tm35_%Y%m%dT%H%MZ.tif\"\n\
                 parameter = \"reflectivity\"\nunit = \"dBZ\"\n"
            )
        };
        let (kept, gone) = ("error-tiles-kept", "error-tiles-gone");
        let server = "[server]\nhost = \"127.0.0.1\"\nport = 8000\n";
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        let both = format!("{server}{}{}", collection(kept), collection(gone));
        std::fs::write(&config_path, both).unwrap();
        let state = crate::watcher::tests::build_state(&config_path);

        let tile = axum::routing::get(
            |axum::extract::Path((id, reason)): axum::extract::Path<(String, String)>| async move {
                let reason = api_wms::ERROR_TILE_REASONS
                    .into_iter()
                    .find(|r| *r == reason)
                    .unwrap();
                let tile = api_wms::ErrorTile {
                    collection: id,
                    reason,
                };
                (axum::Extension(tile), "error tile")
            },
        );
        let app = axum::Router::new()
            .route("/tile/{id}/{reason}", tile)
            .layer(axum::middleware::from_fn(super::metrics_middleware));
        for uri in [
            format!("/tile/{kept}/storage"),
            format!("/tile/{kept}/storage"),
            format!("/tile/{kept}/not_found"),
            format!("/tile/{gone}/internal"),
        ] {
            let request = axum::http::Request::builder()
                .uri(uri)
                .body(axum::body::Body::empty())
                .unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), axum::http::StatusCode::OK);
        }
        let counts = |pairs: &[(&str, u64)]| -> Vec<(String, u64)> {
            pairs.iter().map(|&(r, n)| (r.into(), n)).collect()
        };
        assert_eq!(
            error_tile_series(kept),
            counts(&[("not_found", 1), ("storage", 2)])
        );
        assert_eq!(error_tile_series(gone), counts(&[("internal", 1)]));

        std::fs::write(&config_path, format!("{server}{}", collection(kept))).unwrap();
        super::do_reload(&state).unwrap();
        assert_eq!(error_tile_series(gone), counts(&[]), "removed collection");
        assert_eq!(
            error_tile_series(kept),
            counts(&[("not_found", 1), ("storage", 2)])
        );
    }

    /// `[discovery] catalogue` is server-wide (#1356): a reload that changes
    /// only it redescribes every collection in the new catalogue, on every
    /// API, and keeps the live engines.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_catalogue_only_reload_redescribes_collections_and_keeps_engines() {
        use tower::ServiceExt;
        let fixture = concat!(env!("CARGO_MANIFEST_DIR"), "/../../testdata/radar-tm35fin");
        let config = |catalogue: &str| {
            format!(
                "[server]\nhost = \"127.0.0.1\"\nport = 8000\n\
                 [discovery]\ncatalogue = \"{catalogue}\"\n\
                 [[collections]]\nid = \"radar\"\ntitle = \"Radar\"\ndescription = \"d\"\n\
                 data_path = \"{fixture}\"\nengine_type = \"geotiff\"\napis = [\"edr\", \"maps\"]\n\
                 [collections.geotiff]\nfilename_template = \"radar_tm35_%Y%m%dT%H%MZ.tif\"\n\
                 parameter = \"reflectivity\"\nunit = \"dBZ\"\n\
                 [collections.discovery]\n\
                 wis2_topic = \"weather/surface-based-observations/weather-radar\"\n\
                 wcmp2_record = \"urn:wmo:md:fi-fmi:radar\"\n"
            )
        };
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(&config_path, config("https://one.example")).unwrap();
        let state = crate::watcher::tests::build_state(&config_path);
        let engine = state.geotiff_engines.read().unwrap()[0].clone();
        let record = |state: &super::AdminState| {
            let edr = state.edr.clone();
            async move {
                let request = axum::http::Request::builder()
                    .uri("/collections/radar")
                    .body(axum::body::Body::empty())
                    .unwrap();
                let response = api_edr::router(edr).oneshot(request).await.unwrap();
                let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .unwrap();
                let doc: serde_json::Value = serde_json::from_slice(&body).unwrap();
                doc["links"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|l| l["rel"] == "describedby")
                    .map(|l| l["href"].as_str().unwrap().to_owned())
                    .unwrap()
            }
        };
        let item = "/collections/wis2-discovery-metadata/items/urn:wmo:md:fi-fmi:radar";
        assert_eq!(record(&state).await, format!("https://one.example{item}"));

        std::fs::write(&config_path, config("https://two.example")).unwrap();
        super::do_reload(&state).unwrap();
        assert_eq!(record(&state).await, format!("https://two.example{item}"));
        assert!(
            Arc::ptr_eq(&engine, &state.geotiff_engines.read().unwrap()[0]),
            "the engine is kept"
        );
        for catalogue in [
            state.maps.load().discovery.catalogue().clone(),
            state.tiles.load().discovery.catalogue().clone(),
            state.features.load().discovery.catalogue().clone(),
        ] {
            assert_eq!(catalogue.as_str(), "https://two.example");
        }
    }

    /// `/metrics` as it is now, never a body kept for later scrapes.
    async fn scrape(state: &super::AdminState) -> String {
        String::from_utf8(super::encode_metrics(state)).unwrap()
    }

    /// #1610: scrapes that arrive together, or within a second, get one body
    /// built once on the blocking pool; an older one is built anew. The
    /// budgets' high-water marks are taken when a body is built, so the
    /// shared body carries them to every scrape.
    #[tokio::test]
    async fn scrapes_close_together_share_one_body() {
        async fn get(state: &super::AdminState) -> axum::body::Bytes {
            let response = super::metrics_handler(axum::extract::State(state.clone())).await;
            assert_eq!(response.status(), axum::http::StatusCode::OK);
            assert_eq!(
                response.headers()["content-type"],
                "text/plain; version=0.0.4; charset=utf-8"
            );
            axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap()
        }
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        std::fs::write(
            &config,
            "collections = []\n[server]\nhost = \"127.0.0.1\"\nport = 0\n",
        )
        .unwrap();
        let state = crate::watcher::tests::build_state(&config);
        let (first, second) = tokio::join!(get(&state), get(&state));
        assert!(!first.is_empty());
        assert_eq!(first.as_ptr(), second.as_ptr(), "one body, built once");
        assert_eq!(first.as_ptr(), get(&state).await.as_ptr());
        assert!(std::str::from_utf8(&first)
            .unwrap()
            .contains("tiles3d_queue_capacity"));

        let old = std::time::Instant::now() - 2 * super::METRICS_BODY_AGE;
        state.metrics_body.lock().await.as_mut().unwrap().0 = old;
        let _next = get(&state).await;
        let built = state.metrics_body.lock().await.as_ref().unwrap().0;
        assert!(built > old, "a body past its age is built again");

        // A scraper that goes away mid-build leaves the build running, under
        // the lock, and the next scrape gets its body.
        *state.metrics_body.lock().await = None;
        {
            let mut scrape = std::pin::pin!(get(&state));
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            assert!(std::future::Future::poll(scrape.as_mut(), &mut cx).is_pending());
        }
        let left = tokio::time::timeout(std::time::Duration::from_secs(60), async {
            state.metrics_body.lock().await.clone().unwrap().1
        })
        .await
        .unwrap();
        assert_eq!(left.as_ptr(), get(&state).await.as_ptr());
    }

    /// The series of `collection` in a scrape, `family{labels}` → value.
    fn series_of(text: &str, collection: &str) -> std::collections::BTreeMap<String, f64> {
        let label = format!("collection=\"{collection}\"");
        text.lines()
            .filter(|line| !line.starts_with('#') && line.contains(&label))
            .filter_map(|line| {
                let (series, value) = line.rsplit_once(' ')?;
                Some((series.to_string(), value.parse().ok()?))
            })
            .collect()
    }

    /// #1335: a GRIB source with a message cache has its pre-warm and map
    /// read-ahead counters from the first scrape, at 0 before either runs,
    /// in families of their own.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn grib_background_fill_series_exist_from_boot() {
        let id = "series-grib";
        let grib = concat!(env!("CARGO_MANIFEST_DIR"), "/../../testdata/grib-local");
        let config = format!(
            "[server]\nhost = \"127.0.0.1\"\nport = 8000\n\
             [[collections]]\nid = \"{id}\"\ntitle = \"t\"\ndescription = \"d\"\n\
             engine_type = \"grib\"\napis = [\"wms\"]\n\
             [collections.grib]\ndata_path = \"{grib}\"\nindex_format = \"ecmwf-json\"\n\
             message_cache_mb = 8\n"
        );
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(&config_path, config).unwrap();
        let state = crate::watcher::tests::build_state(&config_path);
        let series = series_of(&scrape(&state).await, id);
        for family in [
            "grib_prewarm_gets_total",
            "grib_prewarm_bytes_total",
            "grib_prewarm_hits_total",
            "grib_read_ahead_gets_total",
            "grib_read_ahead_bytes_total",
            "grib_read_ahead_hits_total",
        ] {
            let line = format!("{family}{{collection=\"{id}\"}}");
            assert_eq!(series.get(&line), Some(&0.0), "{line} in {series:?}");
        }
    }

    /// #1307: every GeoTIFF collection has its tile-cache counters from the
    /// first scrape, at 0 before any lookup; the BUFR, CAP and nowcast
    /// stores report their memory; and a reload that removes a collection
    /// removes its per-collection series, whatever the family, while a
    /// kept one's stay.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn per_collection_series_exist_from_boot_and_go_with_their_collection() {
        let radar = concat!(env!("CARGO_MANIFEST_DIR"), "/../../testdata/radar-tm35fin");
        let geotiff = |id: &str| {
            format!(
                "[[collections]]\nid = \"{id}\"\ntitle = \"t\"\ndescription = \"d\"\n\
                 data_path = \"{radar}\"\nengine_type = \"geotiff\"\napis = [\"wms\"]\n\
                 [collections.geotiff]\nfilename_template = \"radar_tm35_%Y%m%dT%H%MZ.tif\"\n\
                 parameter = \"reflectivity\"\nunit = \"dBZ\"\n"
            )
        };
        let (kept, gone) = ("series-kept", "series-gone");
        let (bufr, cap, nowcast) = ("series-bufr", "series-cap", "series-nowcast");
        let stores = format!(
            "[[collections]]\nid = \"{bufr}\"\ntitle = \"t\"\ndescription = \"d\"\n\
             engine_type = \"bufr\"\napis = [\"edr\"]\n\
             [collections.bufr]\nretention = \"P36500D\"\n[collections.bufr.wis2]\n\
             topics = [\"cache/a/wis2/test/data/core/weather/surface-based-observations/synop\"]\n\
             [[collections]]\nid = \"{nowcast}\"\ntitle = \"t\"\ndescription = \"d\"\n\
             engine_type = \"nowcast\"\napis = [\"wms\"]\n\
             [collections.nowcast]\nsource = \"{kept}\"\n"
        );
        let wis2_cap = format!(
            "[[collections]]\nid = \"{cap}\"\ntitle = \"t\"\ndescription = \"d\"\n\
             engine_type = \"cap\"\napis = [\"features\"]\n\
             [collections.cap]\n[collections.cap.wis2]\n\
             topics = [\"cache/a/wis2/test/data/core/weather/advisories-warnings\"]\n"
        );
        let server = "[server]\nhost = \"127.0.0.1\"\nport = 8000\n";
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        let all = [server, &geotiff(kept), &geotiff(gone), &stores, &wis2_cap].concat();
        std::fs::write(&config_path, all).unwrap();
        let state = crate::watcher::tests::build_state(&config_path);
        let bufr_engine = state.bufr_engines.read().unwrap()[0].clone();
        let fixture = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../testdata/bufr-synop/synop_se-smhi_20260912T0800Z.bufr"
        ))
        .unwrap();
        assert!(bufr_engine.ingest_bytes(&fixture, "fixture", chrono::Utc::now()) > 0);
        bufr_engine.snapshot_if_dirty();

        let text = scrape(&state).await;
        for id in [kept, gone] {
            let series = series_of(&text, id);
            for family in ["tile_cache_hits_total", "tile_cache_misses_total"] {
                let line = format!("{family}{{collection=\"{id}\"}}");
                assert_eq!(series.get(&line), Some(&0.0), "{line} in {series:?}");
            }
            assert!(series.contains_key(&format!("tile_cache_entries{{collection=\"{id}\"}}")));
        }
        let bufr_series = series_of(&text, bufr);
        let value = |series: &std::collections::BTreeMap<String, f64>, line: &str| {
            *series
                .get(line)
                .unwrap_or_else(|| panic!("no {line} in {series:?}"))
        };
        assert!(
            value(
                &bufr_series,
                &format!("bufr_store_bytes{{collection=\"{bufr}\"}}")
            ) > 0.0
        );
        assert!(
            value(
                &bufr_series,
                &format!("bufr_snapshot_bytes{{collection=\"{bufr}\"}}")
            ) > 0.0
        );
        assert_eq!(
            value(
                &bufr_series,
                &format!("bufr_deletion_index_entries{{collection=\"{bufr}\"}}")
            ),
            0.0,
            "no WIS2 message yet"
        );
        let cap_series = series_of(&text, cap);
        for part in ["accumulator", "catalog"] {
            let line = format!("cap_alert_bytes{{collection=\"{cap}\",part=\"{part}\"}}");
            assert!(cap_series.contains_key(&line), "{line} in {cap_series:?}");
        }
        assert!(
            !cap_series.keys().any(|l| l.contains("part=\"geocode\"")),
            "no lookup configured"
        );
        let nowcast_series = series_of(&text, nowcast);
        let line = format!("nowcast_frame_bytes{{collection=\"{nowcast}\"}}");
        assert!(nowcast_series.contains_key(&line), "{line}");
        // #648: the fixed-lead pair counters exist at 0 before any pair, and
        // no CSI gauge claims a score yet.
        for lead in ["30", "60"] {
            let scored = format!(
                "nowcast_lead_scored_pairs_total{{collection=\"{nowcast}\",lead=\"{lead}\"}}"
            );
            assert_eq!(nowcast_series.get(&scored), Some(&0.0), "{scored}");
            for reason in ["no_analysis", "grid_mismatch"] {
                let skipped = format!(
                    "nowcast_lead_skipped_pairs_total{{collection=\"{nowcast}\",lead=\"{lead}\",\
                     reason=\"{reason}\"}}"
                );
                assert_eq!(nowcast_series.get(&skipped), Some(&0.0), "{skipped}");
            }
        }
        assert!(
            !nowcast_series
                .keys()
                .any(|l| l.starts_with("nowcast_lead_csi")
                    || l.starts_with("nowcast_lead_persistence_csi")),
            "{nowcast_series:?}"
        );
        for family in [
            "process_start_time_seconds",
            "render_budget_reserved_peak_bytes",
        ] {
            assert!(
                text.lines().any(|l| l.starts_with(&format!("{family} "))),
                "{family}"
            );
        }

        // Remove one GeoTIFF collection and the CAP one; keep the rest.
        let fewer = [server, &geotiff(kept), &stores].concat();
        std::fs::write(&config_path, fewer).unwrap();
        super::do_reload(&state).unwrap();
        let text = scrape(&state).await;
        assert_eq!(
            series_of(&text, gone),
            Default::default(),
            "removed collection"
        );
        assert_eq!(
            series_of(&text, cap),
            Default::default(),
            "removed collection"
        );
        let line = format!("tile_cache_hits_total{{collection=\"{kept}\"}}");
        assert!(
            series_of(&text, kept).contains_key(&line),
            "kept collection"
        );
        assert!(series_of(&text, bufr)
            .contains_key(&format!("bufr_store_bytes{{collection=\"{bufr}\"}}")));
    }

    /// Every family labelled by `collection` goes through `per_collection`,
    /// so a reload prunes it (#1307): one registered another way would keep
    /// a removed collection's series.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn every_family_with_a_collection_label_is_pruned_on_reload() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        let radar = concat!(env!("CARGO_MANIFEST_DIR"), "/../../testdata/radar-tm35fin");
        std::fs::write(
            &config_path,
            format!(
                "[server]\nhost = \"127.0.0.1\"\nport = 8000\n\
                 [[collections]]\nid = \"pruned-families\"\ntitle = \"t\"\ndescription = \"d\"\n\
                 data_path = \"{radar}\"\nengine_type = \"geotiff\"\napis = [\"wms\"]\n\
                 [collections.geotiff]\nfilename_template = \"radar_tm35_%Y%m%dT%H%MZ.tif\"\n\
                 parameter = \"reflectivity\"\nunit = \"dBZ\"\n"
            ),
        )
        .unwrap();
        let state = crate::watcher::tests::build_state(&config_path);
        scrape(&state).await;
        let pruned: std::collections::HashSet<String> = super::COLLECTION_FAMILIES
            .lock()
            .unwrap()
            .iter()
            .map(|(name, _)| name.clone())
            .collect();
        for family in super::REGISTRY.gather() {
            let labelled = family
                .get_metric()
                .iter()
                .any(|m| m.get_label().iter().any(|l| l.name() == "collection"));
            if labelled {
                assert!(
                    pruned.contains(family.name()),
                    "{} has a collection label but is not registered per_collection",
                    family.name()
                );
            }
        }
    }

    /// #1336: a remote store's retryable answers are on `/metrics` by the
    /// collection that read, the host and the status, retries included. A
    /// store named for a collection the config lacks shows none, and a
    /// reload that removes a collection drops its series for good: a
    /// request it still had in flight does not bring them back.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn retryable_answers_are_counted_per_collection_and_pruned_on_reload() {
        use std::io::{Read, Write};

        // Answers each request with the next queued status line, else 200.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let host = listener.local_addr().unwrap().to_string();
        let queued = Arc::new(std::sync::Mutex::new(
            std::collections::VecDeque::<&str>::new(),
        ));
        let answering = queued.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut head = Vec::new();
                let mut buf = [0; 1024];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => head.extend_from_slice(&buf[..n]),
                    }
                }
                let response = match answering.lock().unwrap().pop_front() {
                    Some(status) => format!(
                        "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    ),
                    None => "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nabcd"
                        .to_string(),
                };
                let _ = stream.write_all(response.as_bytes());
            }
        });
        let read = |collection: &str, statuses: &[&'static str]| {
            queued.lock().unwrap().extend(statuses);
            let url = format!("http://{host}/object");
            let (store, path) = ds_storage::build_http_store(&url).unwrap();
            let store = store.for_collection(collection);
            assert_eq!(store.get(&path).unwrap(), &b"abcd"[..]);
        };
        let line = |id: &str, status: u16| {
            format!(
                "storage_retryable_responses_total\
                 {{collection=\"{id}\",host=\"{host}\",status=\"{status}\"}}"
            )
        };

        let radar = concat!(env!("CARGO_MANIFEST_DIR"), "/../../testdata/radar-tm35fin");
        let geotiff = |id: &str| {
            format!(
                "[[collections]]\nid = \"{id}\"\ntitle = \"t\"\ndescription = \"d\"\n\
                 data_path = \"{radar}\"\nengine_type = \"geotiff\"\napis = [\"wms\"]\n\
                 [collections.geotiff]\nfilename_template = \"radar_tm35_%Y%m%dT%H%MZ.tif\"\n\
                 parameter = \"reflectivity\"\nunit = \"dBZ\"\n"
            )
        };
        let (kept, gone) = ("retryable-kept", "retryable-gone");
        let server = "[server]\nhost = \"127.0.0.1\"\nport = 8000\n";
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            [server, &geotiff(kept), &geotiff(gone)].concat(),
        )
        .unwrap();
        let state = crate::watcher::tests::build_state(&config_path);

        read(kept, &["503 Slow Down"]);
        read(gone, &["502 Bad Gateway", "502 Bad Gateway"]);
        read("retryable-unconfigured", &["503 Slow Down"]);
        let text = scrape(&state).await;
        assert_eq!(series_of(&text, kept).get(&line(kept, 503)), Some(&1.0));
        assert_eq!(series_of(&text, gone).get(&line(gone, 502)), Some(&2.0));
        assert!(!text.contains("retryable-unconfigured"), "{text}");
        read(kept, &["503 Slow Down"]);
        let text = scrape(&state).await;
        assert_eq!(series_of(&text, kept).get(&line(kept, 503)), Some(&2.0));

        std::fs::write(&config_path, [server, &geotiff(kept)].concat()).unwrap();
        super::do_reload(&state).unwrap();
        read(gone, &["502 Bad Gateway"]);
        let text = scrape(&state).await;
        assert!(!text.contains(&format!("collection=\"{gone}\"")), "{text}");
        assert_eq!(series_of(&text, kept).get(&line(kept, 503)), Some(&2.0));
    }

    /// #1560: the operations a collection's fallback source served are on
    /// `/metrics` by collection and pair of sources, until a reload removes
    /// the collection.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn failovers_are_counted_per_collection_and_pruned_on_reload() {
        use ds_storage::object_store::{memory::InMemory, ObjectStoreExt};
        use ds_storage::test_util::ThrottledBucket;

        let radar = concat!(env!("CARGO_MANIFEST_DIR"), "/../../testdata/radar-tm35fin");
        let config = |ids: &[&str]| {
            let mut config = "[server]\nhost = \"127.0.0.1\"\nport = 8000\n".to_string();
            for id in ids {
                config += &format!(
                    "[[collections]]\nid = \"{id}\"\ntitle = \"t\"\ndescription = \"d\"\n\
                     data_path = \"{radar}\"\nengine_type = \"geotiff\"\napis = [\"wms\"]\n\
                     [collections.geotiff]\nfilename_template = \"radar_tm35_%Y%m%dT%H%MZ.tif\"\n\
                     parameter = \"reflectivity\"\nunit = \"dBZ\"\n"
                );
            }
            config
        };
        let (kept, gone) = ("failover-kept", "failover-gone");
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(&config_path, config(&[kept, gone])).unwrap();
        let state = crate::watcher::tests::build_state(&config_path);

        let objects = Arc::new(InMemory::new());
        let path = "object".into();
        objects.put(&path, "abcd".into()).await.unwrap();
        let first = ThrottledBucket::new("first.test/forecasts");
        first.slow_down();
        let read = |id: &str| {
            let second = ThrottledBucket::new("second.test/forecasts");
            let store = first
                .store(objects.clone())
                .with_fallback(second.store(objects.clone()))
                .for_collection(id);
            assert_eq!(store.get(&path).unwrap(), &b"abcd"[..]);
        };
        let line = |id: &str| {
            format!(
                "storage_failovers_total{{collection=\"{id}\",\
                 fallback=\"second.test/forecasts\",reason=\"throttled\",\
                 store=\"first.test/forecasts\"}}"
            )
        };
        read(kept);
        read(gone);
        read(gone);
        let text = scrape(&state).await;
        assert_eq!(series_of(&text, kept).get(&line(kept)), Some(&1.0));
        assert_eq!(series_of(&text, gone).get(&line(gone)), Some(&2.0));

        std::fs::write(&config_path, config(&[kept])).unwrap();
        super::do_reload(&state).unwrap();
        read(kept);
        let text = scrape(&state).await;
        assert!(!text.contains(&format!("collection=\"{gone}\"")), "{text}");
        assert_eq!(series_of(&text, kept).get(&line(kept)), Some(&2.0));
    }

    /// #1613: the listings refused for their size are on `/metrics` by
    /// collection, store and ceiling, until a reload removes the collection.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn refused_listings_are_counted_per_collection_and_pruned_on_reload() {
        use ds_storage::object_store::{memory::InMemory, ObjectStoreExt};

        let radar = concat!(env!("CARGO_MANIFEST_DIR"), "/../../testdata/radar-tm35fin");
        let config = |ids: &[&str]| {
            let mut config = "[server]\nhost = \"127.0.0.1\"\nport = 8000\n".to_string();
            for id in ids {
                config += &format!(
                    "[[collections]]\nid = \"{id}\"\ntitle = \"t\"\ndescription = \"d\"\n\
                     data_path = \"{radar}\"\nengine_type = \"geotiff\"\napis = [\"wms\"]\n\
                     [collections.geotiff]\nfilename_template = \"radar_tm35_%Y%m%dT%H%MZ.tif\"\n\
                     parameter = \"reflectivity\"\nunit = \"dBZ\"\n"
                );
            }
            config
        };
        let (kept, gone) = ("refused-kept", "refused-gone");
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(&config_path, config(&[kept, gone])).unwrap();
        let state = crate::watcher::tests::build_state(&config_path);

        let _ceiling = ds_storage::test_util::listing_ceiling("refused.test", 0, u64::MAX);
        let objects = Arc::new(InMemory::new());
        let path = ds_storage::object_store::path::Path::from("d/1");
        objects.put(&path, "x".into()).await.unwrap();
        let list = |collection: &str| {
            let store = ds_storage::DataStore::remote(objects.clone(), "refused.test")
                .for_collection(collection);
            assert!(store.list(&"d".into()).is_err());
        };
        let line = |id: &str| {
            format!(
                "storage_listings_refused_total{{collection=\"{id}\",limit=\"entries\",\
                 store=\"refused.test\"}}"
            )
        };
        list(kept);
        list(gone);
        list(gone);
        let text = scrape(&state).await;
        assert_eq!(series_of(&text, kept).get(&line(kept)), Some(&1.0));
        assert_eq!(series_of(&text, gone).get(&line(gone)), Some(&2.0));

        std::fs::write(&config_path, config(&[kept])).unwrap();
        super::do_reload(&state).unwrap();
        list(kept);
        list(gone);
        let text = scrape(&state).await;
        assert!(!text.contains(&format!("collection=\"{gone}\"")), "{text}");
        assert_eq!(series_of(&text, kept).get(&line(kept)), Some(&2.0));
    }

    /// An S3 bucket a store is built on reports its request limit and
    /// gauges under `host[:port]/bucket` (#1530), and its series go once no
    /// store is built on it, as after a reload removed its collections.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_bucket_without_a_store_leaves_the_host_series() {
        let radar = concat!(env!("CARGO_MANIFEST_DIR"), "/../../testdata/radar-tm35fin");
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            format!(
                "[server]\nhost = \"127.0.0.1\"\nport = 8000\n[[collections]]\n\
                 id = \"bucket-series\"\ntitle = \"t\"\ndescription = \"d\"\n\
                 data_path = \"{radar}\"\nengine_type = \"geotiff\"\napis = [\"wms\"]\n\
                 [collections.geotiff]\nfilename_template = \"radar_tm35_%Y%m%dT%H%MZ.tif\"\n\
                 parameter = \"reflectivity\"\nunit = \"dBZ\"\n"
            ),
        )
        .unwrap();
        let state = crate::watcher::tests::build_state(&config_path);
        let store =
            ds_storage::build_s3_store_from_parts("http://bucket-series.test:9000", "radar")
                .unwrap();
        let line = "storage_host_request_limit{host=\"bucket-series.test:9000/radar\"}";
        let text = scrape(&state).await;
        assert!(text.contains(&format!("{line} 16")), "{text}");
        assert!(
            text.contains("storage_host_throttled_total{host=\"bucket-series.test:9000/radar\"} 0")
        );
        drop(store);
        let text = scrape(&state).await;
        assert!(!text.contains("bucket-series.test"), "{text}");
    }

    #[test]
    fn classifies_collection_id_by_template_position_under_any_mount() {
        let (api, coll, _) = classify_route(
            "/proxy/maps/collections/radar/map",
            Some("/proxy/maps/collections/{id}/map"),
        );
        assert_eq!(api, "");
        assert_eq!(coll, Some("radar"));
        assert_eq!(
            classify_route("/collections/radar/map", Some("/collections/{id}/map")),
            ("", Some("radar"), "map")
        );
        // A matched route without `{id}` names no collection.
        assert_eq!(
            classify_route("/maps/collections", Some("/maps/collections")).1,
            None
        );
    }

    #[test]
    fn collection_styles_expand_bundle_into_default_plus_extras() {
        let collection: CollectionConfig = toml::from_str(
            r#"
id = "radar-dwd"
title = "DWD"
description = "DWD"
engine_type = "geotiff"

[geotiff]
filename_template = "radar_%Y%m%dT%H%MZ.tif"
parameter = "reflectivity"
unit = "dBZ"
data_path = "/tmp"

[wms]
style_bundle = "radar_multi"
"#,
        )
        .unwrap();

        let bundle: StyleBundle = toml::from_str(
            r#"
id = "radar_multi"

[default]
colormap = "radar_bookbinder"

[[extras]]
name = "radar_dbz"
title = "MeteoCore Radar"
colormap = "radar_dbz"

[[extras]]
name = "radar_fmi"
title = "FMI Radar"
colormap = "radar_fmi"
"#,
        )
        .unwrap();

        let bundles = [bundle];
        let index: HashMap<&str, &StyleBundle> =
            bundles.iter().map(|b| (b.id.as_str(), b)).collect();

        let layers = layer_styles(&collection, &[], &index);
        assert_eq!(layers.len(), 1, "no params → collection layer only");
        let styles = &layers["radar-dwd"];
        assert_eq!(styles.len(), 3, "default + 2 extras expected");
        assert!(styles.contains_key("default"));
        assert_eq!(styles["default"].name, "default");
        assert!(styles.contains_key("radar_dbz"));
        assert_eq!(styles["radar_dbz"].title, "MeteoCore Radar");
        assert!(styles.contains_key("radar_fmi"));
        assert_eq!(styles["radar_fmi"].title, "FMI Radar");
    }

    /// #1063: station symbol layers are opt-in. A station collection that
    /// lists only `tiles` and has no `[postgis.map]` keeps exactly its vector
    /// tiles: no raster tileset, no station layers (so no fingerprint
    /// statement and no style resolution). `wms`/`maps` or the section turn
    /// them on; the events shape is unchanged.
    #[test]
    fn postgis_station_map_layers_are_opt_in() {
        let station = |apis: &[&str], map: bool| {
            let mut c = nowcast_test_collection("obs", "postgis", None);
            c.apis = apis.iter().map(|a| a.to_string()).collect();
            let mut toml =
                String::from("dsn_env = \"OBS_DSN\"\n[observations]\nshape = \"long\"\n");
            if map {
                toml.push_str("[map]\nmax_age = \"PT1H\"\n");
            }
            c.postgis = Some(toml::from_str(&toml).unwrap());
            c
        };
        let wiring = |c: &CollectionConfig| super::station_map_wiring(c);

        assert_eq!(
            wiring(&station(&["edr", "features", "tiles"], false)),
            super::StationMapWiring {
                raster_apis: vec![],
                station_layers: false,
                vector_tiles: true,
            },
            "tiles alone: today's vector tiles only"
        );
        assert_eq!(
            wiring(&station(&["edr", "tiles"], true)),
            super::StationMapWiring {
                raster_apis: vec!["tiles"],
                station_layers: true,
                vector_tiles: true,
            }
        );
        assert_eq!(
            wiring(&station(&["wms", "tiles"], false)),
            super::StationMapWiring {
                raster_apis: vec!["wms", "tiles"],
                station_layers: true,
                vector_tiles: true,
            }
        );
        assert_eq!(wiring(&station(&["maps"], false)).raster_apis, vec!["maps"]);
        assert!(!wiring(&station(&["edr", "features"], false)).station_layers);

        let mut events = station(&["edr", "wms", "tiles"], false);
        events.postgis.as_mut().unwrap().observations.shape = "events".into();
        assert_eq!(
            wiring(&events),
            super::StationMapWiring {
                raster_apis: vec!["wms", "tiles"],
                station_layers: false,
                vector_tiles: false,
            }
        );
        // #503: with `features` too, the events' `tiles` stay the strike
        // layer's raster tiles. Their features page by cursor through
        // Features `/items`; vector tiles of them are not served.
        events.apis = ["edr", "features", "tiles"].map(String::from).to_vec();
        assert_eq!(
            wiring(&events),
            super::StationMapWiring {
                raster_apis: vec!["tiles"],
                station_layers: false,
                vector_tiles: false,
            }
        );
    }

    /// #1063: a PostGIS station collection's styles draw station symbols —
    /// the ground transparent and the nodata marker in the palette's nodata
    /// colour, on every layer and style — and each parameter layer's
    /// midpoint is the middle of its default style's range.
    #[test]
    fn postgis_station_styles_draw_symbols_and_carry_midpoints() {
        let collection: CollectionConfig = toml::from_str(
            r#"
id = "surface-obs"
title = "Surface observations"
description = "Station observations"
engine_type = "postgis"
apis = ["edr", "wms"]

[postgis]
dsn_env = "OBS_DSN"

[postgis.stations]
table = "public.stations"
id_col = "station_id"
label_col = "name"
geom_col = "geom"

[postgis.observations]
shape = "long"
table = "public.observations"
station_fk_col = "station_id"
time_col = "time"
param_col = "parameter"
value_col = "value"

[[postgis.parameters]]
name = "t2m"
label = "Air temperature"
unit = "degC"

[[postgis.parameters]]
name = "rh"
label = "Relative humidity"
unit = "%"

[wms]
colormap = "temperature"

[[wms.parameters]]
name = "t2m"
min = -30.0
max = 20.0

[[wms.styles]]
name = "grey"
title = "Grey"
colormap = "grayscale"
"#,
        )
        .unwrap();
        let params = vec![
            ds_core::map_engine::ParameterInfo {
                name: "t2m".into(),
                title: "Air temperature".into(),
                unit: "degC".into(),
            },
            ds_core::map_engine::ParameterInfo {
                name: "rh".into(),
                title: "Relative humidity".into(),
                unit: "%".into(),
            },
        ];
        let index: HashMap<&str, &StyleBundle> = HashMap::new();
        let layers = layer_styles(&collection, &params, &index);
        for (layer, styles) in &layers {
            for (name, style) in styles {
                assert_eq!(style.colormap.color(None), [0, 0, 0, 0], "{layer} {name}");
                // The palette's nodata colour (transparent here), not the
                // underflow colour the bare palette gives `f64::MIN`.
                assert_eq!(
                    style.colormap.color(Some(engine_postgis::NODATA_MARKER)),
                    [0, 0, 0, 0],
                    "{layer} {name}"
                );
                assert_ne!(
                    style.colormap.color(Some(style.min))[3],
                    0,
                    "{layer} {name}"
                );
            }
        }
        let symbols = super::station_symbols(&layers, "surface-obs", &params);
        assert_eq!(symbols.midpoint("t2m"), -5.0);
        let rh = &layers["surface-obs/rh"]["default"];
        assert_eq!(symbols.midpoint("rh"), (rh.min + rh.max) / 2.0);

        // Without the wrap the same palette paints `f64::MIN` opaque.
        let mut raster = collection.clone();
        raster.engine_type = "querydata".into();
        raster.postgis = None;
        let style = &layer_styles(&raster, &params, &index)["surface-obs/t2m"]["default"];
        assert_ne!(
            style.colormap.color(Some(engine_postgis::NODATA_MARKER))[3],
            0
        );
    }

    /// #1204: a CSV or BUFR station collection's symbol layers are on with
    /// its `[csv.map]`/`[bufr.map]` section or any map API in `apis`; `tiles`
    /// alone opts in too, since these engines have no vector tiles. Nothing
    /// else is wired, and other engines get nothing from the helper.
    #[test]
    fn csv_and_bufr_station_map_layers_are_opt_in() {
        let wiring = |engine_type: &str, apis: &[&str], map: bool| {
            let mut c = nowcast_test_collection("obs", engine_type, None);
            c.apis = apis.iter().map(|a| a.to_string()).collect();
            let section = map.then(ds_core::config::StationMapConfig::default);
            match engine_type {
                "csv" => {
                    c.csv = Some(ds_core::config::CsvConfig { map: section });
                }
                _ => {
                    let mut bufr: ds_core::config::BufrConfig =
                        toml::from_str("data_path = \"x\"").unwrap();
                    bufr.map = section;
                    c.bufr = Some(bufr);
                }
            }
            super::station_map_wiring(&c)
        };
        for engine_type in ["csv", "bufr"] {
            assert_eq!(
                wiring(engine_type, &["edr", "features"], false),
                super::StationMapWiring {
                    raster_apis: vec![],
                    station_layers: false,
                    vector_tiles: false,
                },
                "{engine_type}: no map API, no layers"
            );
            for apis in [
                &["wms"][..],
                &["maps"],
                &["tiles"],
                &["edr", "wms", "maps", "tiles"],
            ] {
                let w = wiring(engine_type, apis, false);
                assert!(w.station_layers, "{engine_type} {apis:?}");
                assert_eq!(
                    w.raster_apis,
                    apis.iter()
                        .filter(|a| **a != "edr")
                        .copied()
                        .collect::<Vec<_>>()
                );
                assert!(!w.vector_tiles);
            }
            assert_eq!(
                wiring(engine_type, &["features", "tiles"], true).raster_apis,
                vec!["tiles"]
            );
        }
        let geojson = nowcast_test_collection("areas", "geojson", None);
        assert!(!super::station_map_wiring(&geojson).station_layers);
        assert!(super::station_map_wiring(&geojson).raster_apis.is_empty());
    }

    /// #1204 end to end through the load: a CSV collection listing the map
    /// APIs and a BUFR one with `[bufr.map]` and `tiles` pass the
    /// `engine_type → apis` allowlist and are registered with each map API
    /// they list, every style wrapped for symbols and each layer's midpoint
    /// handed to the engine; a CSV collection without a map API stays off
    /// the map registries. Rendered through the registry, a frame has
    /// markers.
    #[test]
    fn csv_and_bufr_station_layers_wire_into_the_map_apis() {
        let testdata = concat!(env!("CARGO_MANIFEST_DIR"), "/../../testdata");
        let mut csv = nowcast_test_collection("weather", "csv", None);
        csv.data_path = Some(format!("{testdata}/weather.csv").into());
        csv.apis = ["edr", "wms", "maps", "tiles"].map(String::from).to_vec();
        let mut plain = csv.clone();
        plain.id = "weather-plain".into();
        plain.apis = vec!["edr".to_string(), "features".to_string()];
        let mut bufr = nowcast_test_collection("synop", "bufr", None);
        bufr.apis = ["edr", "features", "tiles"].map(String::from).to_vec();
        bufr.bufr = Some(
            toml::from_str(&format!(
                "data_path = \"{testdata}/bufr-synop\"\nretention = \"P36500D\"\n\
                 [map]\nmarker_size = 4\n"
            ))
            .unwrap(),
        );
        let result = load_with_reuse(&[csv, plain, bufr], super::EngineReuse::default());
        for id in ["weather", "weather-plain", "synop"] {
            let h = health_of(&result, id);
            assert_eq!(
                h.status,
                super::CollectionStatus::Ready,
                "{id}: {:?}",
                h.error
            );
        }
        assert!(result.wms_state.engines.contains_key("weather"));
        assert!(result.maps_state.engines.contains_key("weather"));
        assert!(result.tiles_state.map_engines.contains_key("weather"));
        assert!(!result.wms_state.engines.contains_key("synop"));
        assert!(!result.maps_state.engines.contains_key("synop"));
        assert!(result.tiles_state.map_engines.contains_key("synop"));
        assert!(!result.tiles_state.feature_engines.contains_key("synop"));
        for registry in [
            &result.wms_state.engines,
            &result.maps_state.engines,
            &result.tiles_state.map_engines,
        ] {
            assert!(!registry.contains_key("weather-plain"));
        }
        // One layer per parameter, each styled for symbols: transparent
        // ground, the nodata marker in the palette's nodata colour.
        let temperature = &result.wms_state.styles["weather/temperature"]["default"];
        assert_eq!(temperature.colormap.color(None), [0, 0, 0, 0]);
        assert_eq!(
            temperature
                .colormap
                .color(Some(ds_render::station_symbols::NODATA_MARKER)),
            [0, 0, 0, 0]
        );
        assert!(result
            .tiles_state
            .styles
            .contains_key("synop/air_temperature"));
        // Rendered through the registry: the BUFR fixtures' eight stations
        // at 08:00Z, 4-pixel markers on a whole-world CRS:84 frame.
        let engine = &result.tiles_state.map_engines["synop"];
        let time = "2026-09-12T08:00:00Z".parse().unwrap();
        let tile = engine
            .get_raster_tile(
                [-180.0, -90.0, 180.0, 90.0],
                360,
                180,
                Some(time),
                &ds_core::map_engine::OutputCrs::Wgs84,
                Some("air_temperature"),
                None,
                None,
            )
            .unwrap();
        let painted = tile.values.iter_values().filter(Option::is_some).count();
        assert!(painted >= 4 * 8, "{painted} pixels painted");
    }

    #[test]
    fn collection_styles_fall_back_to_inline_when_no_bundle_referenced() {
        let collection: CollectionConfig = toml::from_str(
            r#"
id = "radar-fmi"
title = "FMI"
description = "FMI"
engine_type = "geotiff"

[geotiff]
filename_template = "radar_%Y%m%dT%H%MZ.tif"
parameter = "reflectivity"
unit = "dBZ"
data_path = "/tmp"

[wms]
colormap = "radar_dbz"

[[wms.styles]]
name = "alt"
title = "Alt"
colormap = "grayscale"
"#,
        )
        .unwrap();

        let index: HashMap<&str, &StyleBundle> = HashMap::new();

        let styles = &layer_styles(&collection, &[], &index)["radar-fmi"];
        assert_eq!(styles.len(), 2);
        assert!(styles.contains_key("default"));
        assert_eq!(
            (styles["default"].min, styles["default"].max),
            (0.0, 70.0),
            "default min/max come from the radar_dbz stops"
        );
        assert!(styles.contains_key("alt"));
        assert_eq!(styles["alt"].title, "Alt");
    }

    #[test]
    fn collection_styles_fall_back_when_bundle_ref_unknown() {
        // Exercises the defensive path in resolve_bundle: validate() normally
        // rejects unresolved refs, but if a caller skips validation the
        // collection must still load with the inline default (viridis) rather
        // than panic.
        let collection: CollectionConfig = toml::from_str(
            r#"
id = "radar-x"
title = "X"
description = "X"
engine_type = "geotiff"

[geotiff]
filename_template = "radar_%Y%m%dT%H%MZ.tif"
parameter = "reflectivity"
unit = "dBZ"
data_path = "/tmp"

[wms]
style_bundle = "does_not_exist"
"#,
        )
        .unwrap();

        let index: HashMap<&str, &StyleBundle> = HashMap::new();
        let styles = &layer_styles(&collection, &[], &index)["radar-x"];

        // Only the default; no extras; the bundle was silently skipped.
        assert_eq!(styles.len(), 1);
        assert!(styles.contains_key("default"));
        assert_eq!(styles["default"].palette.name, "viridis");
        assert_eq!((styles["default"].min, styles["default"].max), (0.0, 1.0));
    }

    #[test]
    fn collection_styles_parameter_tagged_extras_stay_in_collection_map() {
        // The collection-level map returns every extra — scoping by
        // parameter happens in the per-parameter layer maps. This locks the
        // bundle surface stable AND pins the scoping outcome.
        let collection: CollectionConfig = toml::from_str(
            r#"
id = "multi"
title = "Multi"
description = "Multi"
engine_type = "querydata"

[querydata]

[wms]
style_bundle = "mixed"
"#,
        )
        .unwrap();

        let bundle: StyleBundle = toml::from_str(
            r#"
id = "mixed"

[default]
colormap = "viridis"

[[extras]]
name = "wind_only"
colormap = "wind_speed"
parameter = "wind_speed"

[[extras]]
name = "global"
colormap = "grayscale"
"#,
        )
        .unwrap();

        let bundles = [bundle];
        let index: HashMap<&str, &StyleBundle> =
            bundles.iter().map(|b| (b.id.as_str(), b)).collect();
        let params = vec![
            ds_core::map_engine::ParameterInfo {
                name: "wind_speed".to_string(),
                title: "Wind speed".to_string(),
                unit: "m/s".into(),
            },
            ds_core::map_engine::ParameterInfo {
                name: "t2m".to_string(),
                title: "Temperature".to_string(),
                unit: "°C".into(),
            },
        ];
        let layers = layer_styles(&collection, &params, &index);

        let styles = &layers["multi"];
        assert_eq!(styles.len(), 3);
        assert_eq!(styles["wind_only"].parameter.as_deref(), Some("wind_speed"));
        assert!(styles["global"].parameter.is_none());

        // Parameter scoping: the tagged extra only reaches its own layer;
        // the untagged extra reaches every layer.
        let wind = &layers["multi/wind_speed"];
        assert!(wind.contains_key("wind_only"));
        assert!(wind.contains_key("global"));
        let t2m = &layers["multi/t2m"];
        assert!(!t2m.contains_key("wind_only"));
        assert!(t2m.contains_key("global"));
    }

    /// A layer whose engine reports an overlay (#410) draws the reserved
    /// value in the overlay's colour, in every style; one whose engine
    /// reports none keeps its palette, whatever the parameter is called.
    #[test]
    fn styles_draw_the_overlay_the_engine_reports() {
        use ds_core::map_engine::{LayerOverlay, ParameterInfo};
        let collection: CollectionConfig = toml::from_str(
            r#"
id = "c"
title = "C"
description = "C"
engine_type = "querydata"

[querydata]

[wms]
colormap = "radar_dbz"

[[wms.styles]]
name = "gray"
colormap = "grayscale"
"#,
        )
        .unwrap();
        let params = [ParameterInfo {
            name: engine_odim::cells::CELLS_PARAMETER.to_string(),
            title: "Storm cells".to_string(),
            unit: "dBZ".into(),
        }];
        let overlay = LayerOverlay {
            sentinel: -9999.0,
            color: [1, 2, 3, 255],
        };
        for reported in [Some(overlay), None] {
            let engine = Undrawn {
                overlay: reported,
                ..Undrawn::of(&params)
            };
            let layers = collection_layer_styles(
                &ds_render::StyleContext::with_builtins(),
                &mut HashMap::new(),
                &collection,
                &engine,
                &params,
                &HashMap::new(),
            );
            for style in ["default", "gray"] {
                let colormap = &layers["c/CELLS"][style].colormap;
                assert_eq!(
                    colormap.color(Some(overlay.sentinel)) == overlay.color,
                    reported.is_some(),
                    "{style}, {reported:?}"
                );
                assert_ne!(colormap.color(Some(40.0)), overlay.color, "{style}");
            }
        }
    }

    #[test]
    fn edr_state_gets_the_same_resolved_styles() {
        // Task-level wiring pin: a wms+edr collection's resolved styles land
        // in the EDR state (the f=png trajectory plot consumes them).
        let mut c = tm35_source_collection("radar");
        c.apis = vec!["edr".to_string(), "wms".to_string()];
        let result = super::load_collections(
            &ds_render::StyleContext::with_builtins(),
            &[c],
            &[],
            "http://x",
            Default::default(),
            &Default::default(),
            crate::memory_caches::RenderCacheSizes::mb(
                0,
                ds_core::config::DEFAULT_RENDERED_CACHE_MB,
            ),
            super::ReusableCaches::default(),
            super::EngineReuse::default(),
        );
        let edr = &result.edr_state.styles["radar"];
        let wms = &result.wms_state.styles["radar"];
        assert!(edr.contains_key("default"));
        assert_eq!(edr.len(), wms.len(), "EDR and WMS share one resolution");
        assert_eq!(edr["default"].min, wms["default"].min);
        assert_eq!(edr["default"].max, wms["default"].max);
    }

    /// The EDR state holds a PVOL site's per-quantity style layers (#1159):
    /// the `f=png` cross-section resolves each panel's quantity to the very
    /// style WMS draws `LAYERS=<site>/<quantity>` with, a `[[wms.parameters]]`
    /// palette included.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn edr_resolves_each_pvol_quantity_style_as_wms_does() {
        let dir = tempfile::tempdir().unwrap();
        // One volume of site `test` with DBZH and VRAD.
        std::fs::write(
            dir.path().join("pvol.h5"),
            include_bytes!("../../../testdata/pvol-cold-batch.h5"),
        )
        .unwrap();
        let collection: CollectionConfig = toml::from_str(&format!(
            r#"
id = "pvol"
title = "Volumes"
description = "test"
engine_type = "odim-volume"
apis = ["edr", "wms"]
data_path = {path:?}

[odim]
prewarm_sweeps = 0

[wms]
colormap = "radar_dbz"

[[wms.parameters]]
name = "VRAD"
colormap = "viridis"
min = -30.0
max = 30.0
"#,
            path = dir.path().to_str().unwrap()
        ))
        .unwrap();
        let result = super::load_collections(
            &ds_render::StyleContext::with_builtins(),
            &[collection],
            &[],
            "http://x",
            Default::default(),
            &Default::default(),
            crate::memory_caches::RenderCacheSizes::mb(
                0,
                ds_core::config::DEFAULT_RENDERED_CACHE_MB,
            ),
            super::ReusableCaches::default(),
            super::EngineReuse::default(),
        );
        let site = "pvol-test";
        assert_eq!(
            health_of(&result, site).status,
            super::CollectionStatus::Ready
        );
        let info = result.wms_state.engines[site].raster_info_shared();
        for quantity in ["DBZH", "VRAD"] {
            let edr = ds_render::resolve_layer_style(
                &result.edr_state.styles,
                site,
                Some(quantity),
                None,
                "default",
            )
            .unwrap();
            let wms = ds_render::resolve_layer_style(
                &result.wms_state.styles,
                site,
                Some(quantity),
                Some(&info),
                "default",
            )
            .unwrap();
            assert_eq!(edr.layer, format!("{site}/{quantity}"));
            assert_eq!(edr.layer, wms.layer);
            assert!(
                Arc::ptr_eq(&edr.style.colormap, &wms.style.colormap),
                "{quantity}: EDR draws WMS's colormap"
            );
            assert_eq!(
                (edr.style.min, edr.style.max),
                (wms.style.min, wms.style.max)
            );
        }
        let vrad = &result.edr_state.styles["pvol-test/VRAD"]["default"];
        assert_eq!(
            (vrad.palette.name.as_str(), vrad.min, vrad.max),
            ("viridis", -30.0, 30.0)
        );
        // The site's storm-cell layer draws its track trails in their own
        // colour (#410), and no other layer does.
        for (layer, trails) in [("CELLS", true), ("DBZH", false), ("VRAD", false)] {
            let style = &result.wms_state.styles[&format!("{site}/{layer}")]["default"];
            assert_eq!(
                style
                    .colormap
                    .color(Some(engine_odim::cells::CELLS_TRACK_SENTINEL))
                    == engine_odim::cells::CELLS_TRACK_COLOR,
                trails,
                "{layer}"
            );
        }
    }

    /// A PVOL site's 3D Tiles document (#1137): each quantity is drawn with
    /// the default style of its parameter layer, the one `[wms]` gives it,
    /// and the collection page comes from the registries the site entered.
    /// A site is in no Features registry, whatever `apis` says (the network
    /// inventory is, under the source id), so without Maps or Tiles its page
    /// is EDR's.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pvol_sites_draw_each_quantity_in_its_style_and_link_their_page_in_3d_tiles() {
        use axum::{
            body::Body,
            http::{Request, StatusCode},
        };
        use tower::ServiceExt;
        let dir = tempfile::tempdir().unwrap();
        // One volume of site `test` with DBZH and VRAD.
        std::fs::write(
            dir.path().join("pvol.h5"),
            include_bytes!("../../../testdata/pvol-cold-batch.h5"),
        )
        .unwrap();
        let volume = |id: &str, apis: &str| -> CollectionConfig {
            toml::from_str(&format!(
                r#"
id = "{id}"
title = "Volumes"
description = "test"
engine_type = "odim-volume"
apis = {apis}
data_path = {path:?}

[odim]
prewarm_sweeps = 0

[wms]
colormap = "radar_dbz"

[[wms.parameters]]
name = "VRAD"
colormap = "viridis"
min = -30.0
max = 30.0
"#,
                path = dir.path().to_str().unwrap()
            ))
            .unwrap()
        };
        let result = super::load_collections(
            &ds_render::StyleContext::with_builtins(),
            &[
                volume("pvol-edr", r#"["edr", "features", "3dtiles"]"#),
                volume("pvol-maps", r#"["edr", "maps", "3dtiles"]"#),
            ],
            &[],
            "http://x",
            Default::default(),
            &Default::default(),
            crate::memory_caches::RenderCacheSizes::mb(
                0,
                ds_core::config::DEFAULT_RENDERED_CACHE_MB,
            ),
            super::ReusableCaches::default(),
            super::EngineReuse::default(),
        );
        for site in ["pvol-edr-test", "pvol-maps-test"] {
            assert_eq!(
                health_of(&result, site).status,
                super::CollectionStatus::Ready
            );
        }
        let state = &result.tiles_3d_state;
        let page = |id: &str| state.collection_pages.get(id).map(String::as_str);
        assert_eq!(
            page("pvol-edr-test"),
            Some("/edr/collections/pvol-edr-test")
        );
        assert_eq!(page("pvol-maps-test"), Some("/collections/pvol-maps-test"));
        assert_eq!(state.quantity_styles["pvol-edr-test"]["VRAD"].unit(), "m/s");

        let app = api_3dtiles::router(Arc::new(arc_swap::ArcSwap::from_pointee(
            result.tiles_3d_state,
        )));
        let get = |uri: &'static str| {
            let app = app.clone();
            async move {
                let response = app
                    .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::OK, "{uri}");
                let bytes = axum::body::to_bytes(response.into_body(), 1_000_000)
                    .await
                    .unwrap();
                serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()
            }
        };
        let related = |doc: &serde_json::Value| {
            doc["links"]
                .as_array()
                .unwrap()
                .iter()
                .find(|l| l["rel"] == "related" && l["type"] == "text/html")
                .map(|l| l["href"].as_str().unwrap().to_string())
        };
        let doc = get("/collections/pvol-edr-test").await;
        assert_eq!(
            related(&doc).as_deref(),
            Some("http://x/edr/collections/pvol-edr-test?f=html")
        );
        let quantity = |id: &str| {
            doc["quantities"]
                .as_array()
                .unwrap()
                .iter()
                .find(|q| q["id"] == id)
                .unwrap_or_else(|| panic!("{id} in {doc}"))
                .clone()
        };
        // Velocity in m/s over its configured range, no floor; reflectivity
        // keeps dBZ and its 5 dBZ floor.
        let vrad = quantity("VRAD");
        assert_eq!(vrad["unit"], "m/s");
        assert!(vrad["min_value"].is_null());
        assert_eq!(vrad["legend"]["unit"], "m/s");
        assert_eq!(vrad["legend"]["min"], -30.0);
        assert_eq!(vrad["legend"]["max"], 30.0);
        let dbzh = quantity("DBZH");
        assert_eq!(dbzh["unit"], "dBZ");
        assert_eq!(dbzh["min_value"], 5.0);
        let doc = get("/collections/pvol-maps-test").await;
        assert_eq!(
            related(&doc).as_deref(),
            Some("http://x/collections/pvol-maps-test?f=html")
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn edr_items_serve_the_collections_own_feature_engine() {
        // #928: an EDR collection whose engine also implements FeatureEngine
        // gets `items` from that same engine. Listing `edr` enables it (the
        // Features API stays off without `features`); a raster EDR
        // collection gets none.
        use axum::{
            body::Body,
            http::{Request, StatusCode},
        };
        use tower::ServiceExt;
        let dir = tempfile::tempdir().unwrap();
        let csv_path = dir.path().join("obs.csv");
        std::fs::write(
            &csv_path,
            "location,latitude,longitude,time,temperature\n\
             Helsinki,60.17,24.94,2026-01-01T00:00:00Z,-3.0\n\
             Tampere,61.50,23.76,2026-01-01T00:00:00Z,-5.0\n\
             Oulu,65.01,25.47,2026-01-01T00:00:00Z,-9.0\n",
        )
        .unwrap();
        let csv: CollectionConfig = serde_json::from_value(serde_json::json!({
            "id": "obs", "title": "Obs", "description": "CSV stations",
            "engine_type": "csv", "apis": ["edr"],
            "data_path": csv_path.to_str().unwrap()
        }))
        .unwrap();
        let mut radar = tm35_source_collection("radar");
        radar.apis = vec!["edr".to_string(), "wms".to_string()];
        let mut nc = nowcast_test_collection("nc", "nowcast", Some("radar"));
        nc.apis = vec!["edr".to_string()];
        let result = super::load_collections(
            &ds_render::StyleContext::with_builtins(),
            &[csv, radar, nc],
            &[],
            "http://x",
            Default::default(),
            &Default::default(),
            crate::memory_caches::RenderCacheSizes::mb(
                0,
                ds_core::config::DEFAULT_RENDERED_CACHE_MB,
            ),
            super::ReusableCaches::default(),
            super::EngineReuse::default(),
        );
        let items = &result.edr_state.feature_engines;
        assert!(items.contains_key("obs"));
        assert!(items.contains_key("nc"), "nowcast cells are items too");
        assert!(!items.contains_key("radar"), "a raster engine has no items");
        assert!(!result.features_state.engines.contains_key("obs"));
        for id in ["obs", "nc"] {
            assert_eq!(
                Arc::as_ptr(&result.edr_state.engines[id]) as *const (),
                Arc::as_ptr(&items[id]) as *const (),
                "{id}: items come from the collection's own engine"
            );
        }

        let app = api_edr::router(Arc::new(arc_swap::ArcSwap::from_pointee(result.edr_state)));
        let get = |uri: &'static str| {
            let app = app.clone();
            async move {
                let response = app
                    .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                    .await
                    .unwrap();
                let status = response.status();
                let bytes = axum::body::to_bytes(response.into_body(), 1_000_000)
                    .await
                    .unwrap();
                (
                    status,
                    serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
                )
            }
        };
        let (status, page) = get("/collections/obs/items?limit=2").await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert_eq!(page["numberMatched"], 3);
        assert_eq!(page["numberReturned"], 2);
        let (status, _) = get("/collections/obs/items/Helsinki").await;
        assert_eq!(status, StatusCode::OK);
        let (_, metadata) = get("/collections/obs").await;
        assert_eq!(
            metadata["data_queries"]["items"]["link"]["variables"]["query_type"],
            "items"
        );
        let (status, _) = get("/collections/radar/items").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (_, metadata) = get("/collections/radar").await;
        assert!(metadata["data_queries"].get("items").is_none());
    }

    /// Built-in contour styles at load (#1378): a collection drawing one
    /// parameter offers `contours` on its own layer in every map API, a
    /// multi-parameter one only on its parameter layers, a configured style
    /// of that name is kept, and station symbol layers get none.
    #[test]
    fn root_layers_of_one_parameter_offer_built_in_contours() {
        use ds_core::map_engine::{MapEngine, ParameterInfo};
        let engine = |parameters: &[(&str, &str)]| {
            let parameters: Vec<_> = parameters
                .iter()
                .map(|(name, unit)| ParameterInfo {
                    name: name.to_string(),
                    title: name.to_string(),
                    unit: unit.to_string(),
                })
                .collect();
            Undrawn::of(&parameters)
        };
        let collection = |id: &str, engine_type: &str, extra: &str| -> CollectionConfig {
            toml::from_str(&format!(
                "id = \"{id}\"\ntitle = \"t\"\ndescription = \"d\"\n\
                 engine_type = \"{engine_type}\"\n{extra}"
            ))
            .unwrap()
        };
        let named = "[wms]\ncolormap = \"pressure\"\n[[wms.styles]]\nname = \"contours\"\n\
                     contour = { interval = 1.0 }\n";
        let cases: [(&str, &str, &str, Undrawn); 4] = [
            ("one", "geotiff", "", engine(&[])),
            ("many", "grib", "", engine(&[("msl", "hPa"), ("2t", "K")])),
            ("named", "geotiff", named, engine(&[])),
            ("obs", "csv", "", engine(&[])),
        ];
        let ctx = ds_render::StyleContext::with_builtins();
        let bundles = HashMap::new();
        let mut engines: HashMap<String, Arc<dyn MapEngine>> = HashMap::new();
        let mut collections = HashMap::new();
        let mut cache = HashMap::new();
        let mut styles = HashMap::new();
        for (id, engine_type, extra, engine) in cases {
            let config = collection(id, engine_type, extra);
            styles.extend(collection_layer_styles(
                &ctx,
                &mut cache,
                &config,
                &engine,
                &engine.info.parameters,
                &bundles,
            ));
            engines.insert(id.to_string(), Arc::new(engine));
            collections.insert(id.to_string(), config);
        }
        let (mut maps, mut tiles) = (styles.clone(), styles.clone());
        super::default_root_contours(
            &ctx,
            &bundles,
            [
                (&engines, &collections, &mut styles),
                (&engines, &collections, &mut maps),
                (&engines, &collections, &mut tiles),
            ],
        );
        let interval = |styles: &HashMap<String, HashMap<String, ds_render::StyleInfo>>,
                        layer: &str| {
            styles[layer]
                .get(ds_render::CONTOUR_STYLE)
                .map(|s| s.contour.as_ref().unwrap().interval)
        };
        for registry in [&styles, &maps, &tiles] {
            assert_eq!(interval(registry, "one"), Some(4.0));
            assert_eq!(interval(registry, "many"), None);
            assert_eq!(interval(registry, "many/msl"), Some(4.0));
            assert_eq!(interval(registry, "many/2t"), Some(2.0));
            assert_eq!(interval(registry, "named"), Some(1.0));
            assert_eq!(interval(registry, "obs"), None);
        }
        // A station collection's parameter layers get none either.
        let obs = collection("obs-params", "csv", "");
        let obs_engine = engine(&[("msl", "hPa")]);
        let layers = collection_layer_styles(
            &ctx,
            &mut cache,
            &obs,
            &obs_engine,
            &obs_engine.info.parameters,
            &bundles,
        );
        assert!(!layers["obs-params/msl"].contains_key(ds_render::CONTOUR_STYLE));
    }

    /// #97: a bundle style tagged with one parameter is not offered on the
    /// root layer of a collection drawing another one, in any map API. The
    /// collection drawing that parameter, a multi-parameter collection and a
    /// GRIB collection without data yet keep it.
    #[test]
    fn root_layers_of_one_parameter_drop_styles_tagged_with_another() {
        use ds_core::map_engine::{MapEngine, ParameterInfo, RasterInfo};
        struct Info(RasterInfo);
        impl MapEngine for Info {
            fn get_raster_tile(
                &self,
                _: [f64; 4],
                _: u32,
                _: u32,
                _: Option<chrono::DateTime<chrono::Utc>>,
                _: &ds_core::map_engine::OutputCrs,
                _: Option<&str>,
                _: Option<f64>,
                _: Option<chrono::DateTime<chrono::Utc>>,
            ) -> Result<ds_core::map_engine::RasterTile, ds_core::error::DataServerError>
            {
                unreachable!("styles never render")
            }
            fn raster_info(&self) -> RasterInfo {
                self.0.clone()
            }
        }
        let info = |parameter: &str, listed: &[&str]| RasterInfo {
            native_crs: "CRS:84".into(),
            spatial_extent: None,
            times: Vec::new(),
            parameter: parameter.into(),
            unit: String::new(),
            parameters: listed
                .iter()
                .map(|name| ParameterInfo {
                    name: name.to_string(),
                    title: name.to_string(),
                    unit: String::new(),
                })
                .collect(),
            vertical: None,
            grid_size: None,
            layer_subtitle: None,
            reference_times: Vec::new(),
            native_grid: None,
        };
        let bundle: StyleBundle = toml::from_str(
            r#"
id = "shared"
[default]
colormap = "radar_dbz"
[[extras]]
name = "wind"
colormap = "wind_speed"
parameter = "wind_speed"
[[extras]]
name = "gray"
colormap = "grayscale"
"#,
        )
        .unwrap();
        let bundles = HashMap::from([("shared", &bundle)]);
        let ctx = ds_render::StyleContext::with_builtins();
        let mut engines: HashMap<String, Arc<dyn MapEngine>> = HashMap::new();
        let mut collections = HashMap::new();
        let mut cache = HashMap::new();
        let mut styles = HashMap::new();
        for (id, engine_type, info) in [
            ("radar", "geotiff", info("reflectivity", &[])),
            ("listed", "netcdf", info("t2m", &["t2m"])),
            ("wind", "geotiff", info("wind_speed", &[])),
            ("many", "grib", info("t2m", &["t2m", "wind_speed"])),
            ("empty", "grib", info("2t", &[])),
        ] {
            let config: CollectionConfig = toml::from_str(&format!(
                "id = \"{id}\"\ntitle = \"t\"\ndescription = \"d\"\n\
                 engine_type = \"{engine_type}\"\n[wms]\nstyle_bundle = \"shared\"\n"
            ))
            .unwrap();
            let engine = Info(info);
            styles.extend(collection_layer_styles(
                &ctx,
                &mut cache,
                &config,
                &engine,
                &engine.0.parameters,
                &bundles,
            ));
            engines.insert(id.to_string(), Arc::new(engine));
            collections.insert(id.to_string(), config);
        }
        let (mut maps, mut tiles) = (styles.clone(), styles.clone());
        super::drop_foreign_root_styles([
            (&engines, &collections, &mut styles),
            (&engines, &collections, &mut maps),
            (&engines, &collections, &mut tiles),
        ]);
        for registry in [&styles, &maps, &tiles] {
            let names = |layer: &str| {
                let mut names: Vec<&str> = registry[layer].keys().map(String::as_str).collect();
                names.sort_unstable();
                names
            };
            for without in ["radar", "listed", "listed/t2m", "many/t2m"] {
                assert_eq!(names(without), ["default", "gray"], "{without}");
            }
            for with in ["wind", "many", "many/wind_speed", "empty"] {
                assert_eq!(names(with), ["default", "gray", "wind"], "{with}");
            }
        }
    }

    #[test]
    fn validate_style_colormaps_rejects_unknown_names() {
        // A typo'd colormap name is a config error at load, not a silent
        // viridis fallback.
        let bad: CollectionConfig = toml::from_str(
            r#"
id = "radar"
title = "R"
description = "R"
engine_type = "geotiff"

[geotiff]
filename_template = "radar_%Y%m%dT%H%MZ.tif"
parameter = "reflectivity"
unit = "dBZ"
data_path = "/tmp"

[wms]
colormap = "virids"
"#,
        )
        .unwrap();
        let err = super::validate_style_colormaps(
            std::slice::from_ref(&bad),
            &[],
            &[],
            &ds_render::PaletteRegistry::with_builtins(),
        )
        .expect_err("typo'd colormap must be rejected");
        let msg = format!("{err}");
        assert!(msg.contains("virids"), "error names the typo: {msg}");
        assert!(msg.contains("radar"), "error names the collection: {msg}");

        // A valid name (and no wms at all) passes.
        let mut ok = bad.clone();
        ok.wms.as_mut().unwrap().colormap = Some("radar_dbz".into());
        super::validate_style_colormaps(
            std::slice::from_ref(&ok),
            &[],
            &[],
            &ds_render::PaletteRegistry::with_builtins(),
        )
        .expect("valid name passes");

        // A bundle extra with an unknown name is rejected too.
        let bundle: StyleBundle = toml::from_str(
            r#"
id = "b"

[default]
colormap = "viridis"

[[extras]]
name = "x"
colormap = "no_such_map"
"#,
        )
        .unwrap();
        let err = super::validate_style_colormaps(
            &[],
            std::slice::from_ref(&bundle),
            &[],
            &ds_render::PaletteRegistry::with_builtins(),
        )
        .expect_err("unknown bundle extra colormap must be rejected");
        assert!(format!("{err}").contains("no_such_map"));
    }

    /// #209: `[server] render_concurrency` sizes the render slots every API
    /// state shares, and `/metrics` reports it. Runs in a child process: the
    /// slot count is process-global and fixed by its first read.
    #[test]
    fn configured_render_concurrency_reaches_slots_and_metrics() {
        const CHILD: &str = "MC_TEST_SERVER_RENDER_CONCURRENCY_CHILD";
        const NAME: &str = "admin::tests::configured_render_concurrency_reaches_slots_and_metrics";
        if std::env::var_os(CHILD).is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--nocapture"])
                .env(CHILD, "1")
                .status()
                .unwrap();
            assert!(status.success(), "{NAME} failed in its child process");
            return;
        }
        assert_eq!(super::init_render_concurrency(Some(3)), Ok(3));
        let result = super::load_collections(
            &ds_render::StyleContext::with_builtins(),
            &[],
            &[],
            "http://x",
            Default::default(),
            &Default::default(),
            crate::memory_caches::RenderCacheSizes::mb(
                0,
                ds_core::config::DEFAULT_RENDERED_CACHE_MB,
            ),
            super::ReusableCaches::default(),
            super::EngineReuse::default(),
        );
        assert_eq!(result.wms_state.render_semaphore.available_permits(), 3);
        // Every raster API shares the slots; 3D Tiles content has its own
        // pool (#380), pinned by `tiles_3d_content_pool_is_not_the_raster_render_pool`.
        for other in [
            &result.maps_state.render_semaphore,
            &result.tiles_state.render_semaphore,
        ] {
            assert!(Arc::ptr_eq(&result.wms_state.render_semaphore, other));
        }
        use super::Encoder as _;
        let mut text = Vec::new();
        super::TextEncoder::new()
            .encode(&super::REGISTRY.gather(), &mut text)
            .unwrap();
        let text = String::from_utf8(text).unwrap();
        assert!(
            text.lines().any(|l| l == "render_semaphore_total 3"),
            "{text}"
        );

        // A reload cannot resize the slots: an unchanged value is silent, a
        // different one (or dropping the key: the default is at least 8)
        // asks for a restart.
        assert_eq!(super::render_concurrency_reload_warning(Some(3)), None);
        for reloaded in [Some(4), None] {
            let warning = super::render_concurrency_reload_warning(reloaded).unwrap();
            assert!(warning.contains("restart to apply"), "{warning}");
        }
        assert!(super::init_render_concurrency(Some(4)).is_err());
    }

    /// #1000, #1002, #1559: `[server] state_dir` reaches the CAP, BUFR,
    /// GRIB and NetCDF engines `load_collections` builds — a WIS2
    /// collection, a GRIB catalog and a remote NetCDF collection snapshot
    /// into it. Runs in a child process: the state
    /// directory is process-global and fixed at boot.
    #[test]
    fn state_dir_reaches_the_engines_that_snapshot() {
        const CHILD: &str = "MC_TEST_SERVER_STATE_DIR_CHILD";
        const NAME: &str = "admin::tests::state_dir_reaches_the_engines_that_snapshot";
        if std::env::var_os(CHILD).is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--nocapture"])
                .env(CHILD, "1")
                .status()
                .unwrap();
            assert!(status.success(), "{NAME} failed in its child process");
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        let grib_local = concat!(env!("CARGO_MANIFEST_DIR"), "/../../testdata/grib-local");
        std::fs::write(
            &config_path,
            format!(
                "[server]\nhost = \"127.0.0.1\"\nport = 8000\nstate_dir = \"var/state\"\n\
                 [[collections]]\nid = \"cap-wis2\"\ntitle = \"t\"\ndescription = \"d\"\n\
                 engine_type = \"cap\"\napis = [\"features\"]\n\
                 [collections.cap]\n[collections.cap.wis2]\n\
                 topics = [\"cache/a/wis2/test/data/core/weather/advisories-warnings\"]\n\
                 [[collections]]\nid = \"obs-wis2\"\ntitle = \"t\"\ndescription = \"d\"\n\
                 engine_type = \"bufr\"\napis = [\"edr\", \"features\"]\n\
                 [collections.bufr]\nretention = \"P36500D\"\n[collections.bufr.wis2]\n\
                 topics = [\"cache/a/wis2/test/data/core/weather/surface-based-observations/synop\"]\n\
                 [[collections]]\nid = \"nwp\"\ntitle = \"t\"\ndescription = \"d\"\n\
                 engine_type = \"grib\"\napis = [\"edr\"]\n\
                 [collections.grib]\ndata_path = \"{grib_local}\"\n\
                 [[collections]]\nid = \"nc\"\ntitle = \"t\"\ndescription = \"d\"\n\
                 engine_type = \"netcdf\"\napis = [\"wms\"]\n\
                 [collections.netcdf]\ndata_path = \"http://127.0.0.1:9/nc/\"\n\
                 filename_template = \"f_{{lead}}_%Y%m%dT{{run}}Z.nc\"\n\
                 run_hours = [0]\nleads = [0]\ntime_window = \"-PT48H\"\n",
            ),
        )
        .unwrap();
        let (config, _) =
            ds_core::config::ServerConfig::from_file(config_path.to_str().unwrap()).unwrap();
        let dir = tmp.path().join("var/state");
        // What an earlier process left for the NetCDF collection, whose
        // server (nothing listens there) no longer answers.
        std::fs::create_dir_all(&dir).unwrap();
        let run = chrono::Utc::now()
            .date_naive()
            .and_time(chrono::NaiveTime::MIN)
            .and_utc();
        let left = serde_json::json!({
            "format": "meteocore/netcdf-catalog", "version": 1, "collection": "nc",
            "written_at": run,
            "source": {
                "data_path": "http://127.0.0.1:9/nc/", "opendap": false, "catalog_url": null,
                "prefix_pattern": null, "filename_template": "f_{lead}_%Y%m%dT{run}Z.nc",
                "variables": null, "member": 0,
            },
            "transform": {
                "origin_x": 20.0, "origin_y": 70.0, "pixel_width": 1.0, "pixel_height": 1.0,
                "width": 4, "height": 3, "crs": "Wgs84",
            },
            "flipped": false,
            "variables": [{
                "name": "t2m", "title": "T", "units": "K", "standard_name": "air_temperature",
                "levels": [], "pressure": null,
            }],
            "reads": [[{
                "dims": ["Time", {"Whole": 3}, {"Whole": 4}], "stored": "Float",
                "unsigned": false, "scale": 1.0_f64.to_bits(), "offset": 0, "fill": [],
                "chunk_bytes": 48, "field_bytes": 48, "levels": [], "dap": null,
            }]],
            "files": [{
                "key": format!("nc/f_00_{}T00Z.nc", run.format("%Y%m%d")),
                "version": {"size": 1000, "last_modified": run, "e_tag": null},
                "run": run, "times": [run], "reads": 0,
            }],
        });
        let nc_file = dir.join("nc.netcdf.state");
        let mut gz = flate2::write::GzEncoder::new(
            std::fs::File::create(&nc_file).unwrap(),
            flate2::Compression::fast(),
        );
        serde_json::to_writer(&mut gz, &left).unwrap();
        gz.finish().unwrap();
        super::init_state_store(config.server.state_dir_path(&config_path));
        assert!(dir.is_dir(), "state_dir is created at boot");
        assert_eq!(super::state_dir(), Some(dir.as_path()));
        assert!(super::state_store().is_some());

        let load = || {
            super::load_collections(
                &ds_render::StyleContext::with_builtins(),
                &config.collections,
                &[],
                "http://x",
                Default::default(),
                &Default::default(),
                crate::memory_caches::RenderCacheSizes::mb(
                    0,
                    ds_core::config::DEFAULT_RENDERED_CACHE_MB,
                ),
                super::ReusableCaches::default(),
                super::EngineReuse::default(),
            )
        };
        let result = load();
        assert_eq!(result.cap_engines.len(), 1);
        // A WIS2 engine flushes its accumulator on shutdown, under the
        // collection's key: `<state_dir>/cap-wis2.cap.state`.
        let filling_since = "2020-01-01T00:00:00Z";
        result.cap_engines[0]
            .wis2_source()
            .unwrap()
            .mark_filling(filling_since.parse().unwrap());
        result.cap_engines[0].shutdown();
        let read = || -> serde_json::Value {
            serde_json::from_slice(&std::fs::read(dir.join("cap-wis2.cap.state")).unwrap()).unwrap()
        };
        assert_eq!(read()["collection"], "cap-wis2");
        assert_eq!(read()["filling_since"], filling_since);
        // The next build restores it — a fresh snapshot keeps its warm-up
        // clock, which a cold start would have lost — and flushes it back.
        load().cap_engines[0].shutdown();
        assert_eq!(read()["filling_since"], filling_since);

        // A WIS2 BUFR store likewise, under `<state_dir>/obs-wis2.bufr.state`
        // (gzip-compressed): the next build serves its reports at once.
        assert_eq!(result.bufr_engines.len(), 1);
        let fixture = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../testdata/bufr-synop/synop_se-smhi_20260912T0800Z.bufr"
        ))
        .unwrap();
        let bufr = &result.bufr_engines[0];
        let ingested = bufr.ingest_bytes(&fixture, "fixture", chrono::Utc::now());
        assert!(ingested > 0);
        bufr.shutdown();
        let file = dir.join("obs-wis2.bufr.state");
        assert!(std::fs::read(&file).unwrap().starts_with(&[0x1f, 0x8b]));
        let restored = load();
        assert_eq!(restored.bufr_engines[0].gauges(), (1, ingested));
        restored.bufr_engines[0].shutdown();

        // A GRIB source's catalog, under `<state_dir>/nwp.grib.state`
        // (gzip-compressed): its poll loop writes it after a scan, and its
        // shutdown flushes it (#1559).
        assert_eq!(result.grib_engines.len(), 1);
        let file = dir.join("nwp.grib.state");
        assert!(!file.exists(), "no poll has run");
        result.grib_engines[0].shutdown();
        assert!(std::fs::read(&file).unwrap().starts_with(&[0x1f, 0x8b]));
        // The next build restores it and catalogues the same runs.
        let extent = |engine: &engine_grib::GribEngine| {
            ds_core::edr_engine::EdrEngine::get_temporal_extent(engine)
        };
        let again = load();
        assert!(extent(&again.grib_engines[0]).is_some());
        assert_eq!(
            extent(&again.grib_engines[0]),
            extent(&result.grib_engines[0])
        );

        // A remote NetCDF collection's files, under
        // `<state_dir>/nc.netcdf.state`: listed with its server out of
        // reach, layers included, and flushed at shutdown.
        assert_eq!(result.netcdf_engines.len(), 1);
        let nc = &result.netcdf_engines[0];
        assert_eq!(nc.times(), [run]);
        assert_eq!(nc.newest_time(), Some(run));
        assert!(result.wms_state.engines.contains_key("nc"));
        std::fs::remove_file(&nc_file).unwrap();
        nc.shutdown();
        assert!(std::fs::read(&nc_file).unwrap().starts_with(&[0x1f, 0x8b]));
    }

    /// #1036: a reload that rebuilds a WIS2 CAP or BUFR collection hands
    /// everything the replaced engine received to the new one, which
    /// serves it from the swap on; a rejected reload shuts nothing down.
    /// No state store: the take-over is in memory. No broker either: the
    /// reload spawns the new engines' poll loops, which find nothing at
    /// `127.0.0.1:1`.
    #[test]
    fn a_reload_that_rebuilds_a_wis2_collection_keeps_what_it_received() {
        let testdata = concat!(env!("CARGO_MANIFEST_DIR"), "/../../testdata");
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        // A changed title rebuilds a collection. The file-fed CAP
        // collection is the one that is ready, so the reload is accepted.
        let write = |title: &str, with_ready: bool| {
            let ready = if with_ready {
                format!(
                    "[[collections]]\nid = \"cap-file\"\ntitle = \"t\"\ndescription = \"d\"\n\
                     engine_type = \"cap\"\napis = [\"features\"]\n\
                     [collections.cap]\ndata_path = \"{testdata}/cap\"\n"
                )
            } else {
                String::new()
            };
            std::fs::write(
                &config_path,
                format!(
                    "[server]\nhost = \"127.0.0.1\"\nport = 8000\n{ready}\
                     [[collections]]\nid = \"cap-wis2\"\ntitle = \"{title}\"\ndescription = \"d\"\n\
                     engine_type = \"cap\"\napis = [\"features\"]\n\
                     [collections.cap]\n[collections.cap.wis2]\nbroker = \"mqtt://127.0.0.1:1\"\n\
                     topics = [\"cache/a/wis2/test/data/core/weather/advisories-warnings\"]\n\
                     [[collections]]\nid = \"obs-wis2\"\ntitle = \"{title}\"\ndescription = \"d\"\n\
                     engine_type = \"bufr\"\napis = [\"edr\", \"features\"]\n\
                     [collections.bufr]\nretention = \"P36500D\"\n[collections.bufr.wis2]\n\
                     broker = \"mqtt://127.0.0.1:1\"\n\
                     topics = [\"cache/a/wis2/test/data/core/weather/surface-based-observations/synop\"]\n"
                ),
            )
            .unwrap();
        };
        let alert = |identifier: &str| ds_wis2::Resolved {
            notification: ds_wis2::Notification {
                topic: "cache/a/wis2/test/data/core/weather/advisories-warnings".into(),
                centre_id: None,
                id: format!("id-{identifier}"),
                data_id: format!("d-{identifier}"),
                pubtime: chrono::Utc::now(),
                datetime: None,
                start_datetime: None,
                end_datetime: None,
                geometry: None,
                integrity: None,
                content: None,
                links: Vec::new(),
                metadata_id: None,
                wigos_station_identifier: None,
                global_cache: None,
                extra: Default::default(),
            },
            payload: Some(ds_wis2::Payload {
                bytes: std::fs::read_to_string(format!("{testdata}/cap/helsinki-flood.xml"))
                    .unwrap()
                    .replace("urn:test:helsinki-flood-1", identifier)
                    .replace(
                        "<severity>Severe</severity>",
                        "<severity>Severe</severity><expires>2099-01-01T00:00:00+00:00</expires>",
                    )
                    .into_bytes()
                    .into(),
                source: ds_wis2::PayloadSource::Inline,
                media_type: None,
                verified: None,
            }),
        };
        let receive = |cap: &engine_cap::CapEngine, identifier: &str| {
            cap.wis2_source().unwrap().apply_with_hint(
                alert(identifier),
                None,
                "test",
                chrono::Utc::now(),
            );
        };
        let live = |state: &super::AdminState| {
            let cap = state
                .cap_engines
                .read()
                .unwrap()
                .iter()
                .find(|e| e.collection_id() == "cap-wis2")
                .unwrap()
                .clone();
            (cap, state.bufr_engines.read().unwrap()[0].clone())
        };

        write("v1", true);
        let state = crate::watcher::tests::build_state(&config_path);
        let (old_cap, old_bufr) = live(&state);
        // What their poll loops would have applied since the boot.
        receive(&old_cap, "a");
        old_cap.refresh().unwrap();
        let fixture = std::fs::read(format!(
            "{testdata}/bufr-synop/synop_se-smhi_20260912T0800Z.bufr"
        ))
        .unwrap();
        let reports = old_bufr.ingest_bytes(&fixture, "fixture", chrono::Utc::now());
        assert!(reports > 0);

        write("v2", true);
        super::do_reload(&state).unwrap();
        let (cap, bufr) = live(&state);
        assert!(!Arc::ptr_eq(&cap, &old_cap) && !Arc::ptr_eq(&bufr, &old_bufr));
        assert_eq!(cap.wis2_source().unwrap().len(), 1);
        assert!(cap.record_count() > 0);
        assert_eq!(cap.record_count(), old_cap.record_count());
        assert_eq!(bufr.gauges(), (1, reports));
        // The replaced engine is shut down: nothing more lands in it.
        receive(&old_cap, "late");
        assert_eq!(old_cap.wis2_source().unwrap().len(), 1);

        // Rejected (no collection would be ready): the live engines stay
        // and keep receiving.
        write("v3", false);
        assert!(matches!(
            super::do_reload(&state),
            Err(super::ReloadError::NoReadyCollections { .. })
        ));
        let (still_cap, still_bufr) = live(&state);
        assert!(Arc::ptr_eq(&still_cap, &cap) && Arc::ptr_eq(&still_bufr, &bufr));
        receive(&cap, "b");
        assert_eq!(cap.wis2_source().unwrap().len(), 2);

        cap.shutdown();
        bufr.shutdown();
    }

    /// WCMP2 records learned from WIS2 notifications (#1356): each valid
    /// `metadata_id` becomes one `describedby` link, sorted by id, on EDR,
    /// Features and the shared root; an invalid or repeated one adds
    /// nothing; a configured record replaces the learned ones. A reload
    /// that rebuilds a collection keeps its records and one that removes
    /// it drops them.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn wis2_notifications_link_the_records_they_name() {
        use tower::ServiceExt;
        let testdata = concat!(env!("CARGO_MANIFEST_DIR"), "/../../testdata");
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        let cap = |id: &str, extra: &str| {
            format!(
                "[[collections]]\nid = \"{id}\"\ntitle = \"t\"\ndescription = \"d\"\n\
                 engine_type = \"cap\"\napis = [\"features\"]\n{extra}\
                 [collections.cap]\n[collections.cap.wis2]\nbroker = \"mqtt://127.0.0.1:1\"\n\
                 topics = [\"cache/a/wis2/test/data/core/weather/advisories-warnings\"]\n"
            )
        };
        let write = |obs_title: &str, with_cap: bool| {
            let ready = format!(
                "[[collections]]\nid = \"cap-file\"\ntitle = \"t\"\ndescription = \"d\"\n\
                 engine_type = \"cap\"\napis = [\"features\"]\n\
                 [collections.cap]\ndata_path = \"{testdata}/cap\"\n"
            );
            let obs = format!(
                "[[collections]]\nid = \"obs-wis2\"\ntitle = \"{obs_title}\"\ndescription = \"d\"\n\
                 engine_type = \"bufr\"\napis = [\"edr\", \"features\"]\n\
                 [collections.bufr]\nretention = \"P36500D\"\n[collections.bufr.wis2]\n\
                 broker = \"mqtt://127.0.0.1:1\"\n\
                 topics = [\"cache/a/wis2/test/data/core/weather/surface-based-observations/synop\"]\n"
            );
            let configured = cap(
                "cap-configured",
                "[collections.discovery]\nwcmp2_record = \"urn:wmo:md:test:configured\"\n",
            );
            let learning = if with_cap {
                cap("cap-wis2", "")
            } else {
                String::new()
            };
            std::fs::write(
                &config_path,
                format!(
                    "[server]\nhost = \"127.0.0.1\"\nport = 8000\n\
                     {ready}{obs}{configured}{learning}"
                ),
            )
            .unwrap();
        };
        let notification = |data_id: &str, metadata_id: &str| ds_wis2::Notification {
            topic: "cache/a/wis2/test/data/core/weather".into(),
            // The record's own centre: no other teaches it (#1612).
            centre_id: metadata_id.split(':').nth(3).map(String::from),
            id: format!("id-{data_id}"),
            data_id: data_id.into(),
            pubtime: chrono::Utc::now(),
            datetime: None,
            start_datetime: None,
            end_datetime: None,
            geometry: None,
            integrity: None,
            content: None,
            links: Vec::new(),
            metadata_id: Some(metadata_id.into()),
            wigos_station_identifier: None,
            global_cache: None,
            extra: Default::default(),
        };
        let payload = |bytes: Vec<u8>| ds_wis2::Payload {
            bytes: bytes.into(),
            source: ds_wis2::PayloadSource::Inline,
            media_type: None,
            verified: None,
        };
        let synop = std::fs::read(format!(
            "{testdata}/bufr-synop/synop_se-smhi_20260912T0800Z.bufr"
        ))
        .unwrap();
        let observe = |state: &super::AdminState, metadata_id: &str| {
            let bufr = state.bufr_engines.read().unwrap()[0].clone();
            bufr.apply_notification(ds_wis2::Resolved {
                notification: notification("synop", metadata_id),
                payload: Some(payload(synop.clone())),
            });
        };
        let alert = std::fs::read(format!("{testdata}/cap/helsinki-flood.xml")).unwrap();
        let warn = |state: &super::AdminState, id: &str, metadata_id: &str| {
            let engines = state.cap_engines.read().unwrap();
            let cap = engines.iter().find(|e| e.collection_id() == id).unwrap();
            cap.wis2_source().unwrap().apply_with_hint(
                ds_wis2::Resolved {
                    notification: notification("alert", metadata_id),
                    payload: Some(payload(alert.clone())),
                },
                None,
                id,
                chrono::Utc::now(),
            );
        };
        // The `describedby` hrefs of a collection document, in order.
        let records = |app: axum::Router, path: String| async move {
            let request = axum::http::Request::builder()
                .uri(path.as_str())
                .body(axum::body::Body::empty())
                .unwrap();
            let response = app.oneshot(request).await.unwrap();
            assert_eq!(response.status(), axum::http::StatusCode::OK, "{path}");
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let doc: serde_json::Value = serde_json::from_slice(&body).unwrap();
            doc["links"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|l| l["rel"] == "describedby")
                .map(|l| {
                    let href = l["href"].as_str().unwrap();
                    href.rsplit('/').next().unwrap().to_owned()
                })
                .collect::<Vec<_>>()
        };
        let surfaces = |state: &super::AdminState| {
            let shared = api_common::shared::router(api_common::shared::SharedApi::new(
                "",
                vec![
                    Arc::new(super::shared_maps_block(
                        state.maps.clone(),
                        state.tiles.clone(),
                    )),
                    Arc::new(api_tiles::TilesBlock::new(state.tiles.clone())),
                    Arc::new(api_features::FeaturesBlock::new(state.features.clone())),
                ],
                vec![],
            ));
            [
                ("edr", api_edr::router(state.edr.clone())),
                ("features", api_features::router(state.features.clone())),
                ("shared", shared),
            ]
        };
        let described = |state: &super::AdminState, id: &'static str| {
            let apps = surfaces(state);
            async move {
                let mut seen = Vec::new();
                for (surface, app) in apps {
                    if surface == "edr" && id != "obs-wis2" {
                        continue;
                    }
                    seen.push((surface, records(app, format!("/collections/{id}")).await));
                }
                seen
            }
        };

        write("v1", true);
        let state = crate::watcher::tests::build_state(&config_path);
        observe(&state, "urn:wmo:md:se-smhi:synop");
        observe(&state, "urn:wmo:md:se-smhi:synop");
        observe(&state, "not a record id");
        observe(&state, "urn:wmo:md:fi-fmi:synop");
        warn(&state, "cap-wis2", "urn:wmo:md:eu-eumetnet:warnings");
        warn(&state, "cap-configured", "urn:wmo:md:eu-eumetnet:warnings");
        let synop_records = ["urn:wmo:md:fi-fmi:synop", "urn:wmo:md:se-smhi:synop"];
        for (surface, hrefs) in described(&state, "obs-wis2").await {
            assert_eq!(hrefs, synop_records, "{surface}");
        }
        for (surface, hrefs) in described(&state, "cap-wis2").await {
            assert_eq!(hrefs, ["urn:wmo:md:eu-eumetnet:warnings"], "{surface}");
        }
        for (surface, hrefs) in described(&state, "cap-configured").await {
            assert_eq!(hrefs, ["urn:wmo:md:test:configured"], "{surface}");
        }

        // A changed title rebuilds the BUFR collection: its records stay,
        // and its new engine learns into the same registry.
        let old_bufr = state.bufr_engines.read().unwrap()[0].clone();
        write("v2", true);
        super::do_reload(&state).unwrap();
        assert!(!Arc::ptr_eq(
            &old_bufr,
            &state.bufr_engines.read().unwrap()[0]
        ));
        for (surface, hrefs) in described(&state, "obs-wis2").await {
            assert_eq!(hrefs, synop_records, "{surface}");
        }
        observe(&state, "urn:wmo:md:dk-dmi:synop");
        assert_eq!(
            state.learned_records.get("obs-wis2").unwrap().len(),
            3,
            "the rebuilt engine learns"
        );

        // Removing a collection drops what it learned.
        write("v2", false);
        super::do_reload(&state).unwrap();
        assert!(state.learned_records.get("cap-wis2").is_none());
        assert!(state.learned_records.get("obs-wis2").is_some());

        for engine in state.cap_engines.read().unwrap().iter() {
            engine.shutdown();
        }
        state.bufr_engines.read().unwrap()[0].shutdown();
        old_bufr.shutdown();
    }

    /// A GRIB source with `[grib.wis2]` (#1765): a file announced is served,
    /// `/health` tells of the broker for each level collection, and the
    /// record the notification names is linked from each, across a reload.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_grib_file_announced_over_wis2_is_served_by_its_level_collection() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        let data = dir.path().join("data");
        let root = data.to_str().unwrap();
        let write = |title: &str| {
            let config = format!(
                "[server]\nhost = \"127.0.0.1\"\nport = 8000\n\
                 [[collections]]\nid = \"gdps\"\ntitle = \"{title}\"\ndescription = \"d\"\n\
                 engine_type = \"grib\"\napis = [\"edr\", \"wms\"]\n[collections.grib]\n\
                 data_path = \"{root}\"\nrun_hours = [0, 6, 12, 18]\nmax_runs = 1\n\
                 level_types = [\"single\", \"pressure\"]\n[collections.grib.files]\n\
                 filename_template = \"%Y%m%dT{{run}}Z_{{parameter}}_PT{{lead:3}}H.grib2\"\n\
                 leads = \"0/3/3\"\nparameters = [{{ file = \"T\", name = \"t\" }}]\n\
                 [collections.grib.wis2]\nbroker = \"mqtt://127.0.0.1:1\"\n\
                 topics = [\"cache/a/wis2/ca-eccc-msc/data/core/weather/prediction/#\"]\n\
                 download_allowlist = [\"https://dd1.weather.gc.ca/\"]\n"
            );
            std::fs::write(&config_path, config).unwrap();
        };
        let now = chrono::Utc::now();
        let hour = chrono::Timelike::hour(&now) / 6 * 6;
        let day = now.format("%Y%m%d");
        let name = |lead: u32| format!("{day}T{hour:02}Z_T_PT{lead:03}H.grib2");
        let field = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../testdata/grib-jpeg2000/synthetic.grib2"
        ))
        .unwrap();
        std::fs::create_dir_all(&data).unwrap();
        let recorded: serde_json::Value = serde_json::from_str(include_str!(
            "../../ds-wis2/tests/fixtures/wnm-msc-model-file-cache.json"
        ))
        .unwrap();
        let announce = |state: &super::AdminState, lead: u32| {
            std::fs::write(data.join(name(lead)), &field).unwrap();
            let mut message = recorded["message"].clone();
            let href = format!("https://dd1.weather.gc.ca/{}", name(lead));
            message["links"][0]["href"] = href.into();
            message["links"][0]["length"] = field.len().into();
            let topic = recorded["topic"].as_str().unwrap();
            let message = serde_json::to_vec(&message).unwrap();
            let n = ds_wis2::parse_notification(topic, &message).unwrap();
            state.grib_engines.read().unwrap()[0].apply_notification(&n);
        };

        // The first file is found by the scan, the level collection built.
        write("v1");
        std::fs::write(data.join(name(0)), &field).unwrap();
        let hour_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        let written = std::fs::File::options()
            .write(true)
            .open(data.join(name(0)));
        written.unwrap().set_modified(hour_ago).unwrap();
        let state = crate::watcher::tests::build_state(&config_path);
        assert!(state.learned_records.get("gdps-single").is_none());
        announce(&state, 0);
        announce(&state, 3);
        super::do_reload(&state).unwrap();
        let record = "urn:wmo:md:ca-eccc-msc:25106965-dc25-4399-8ad7-da0f47ce80e8";
        let learned = |state: &super::AdminState| {
            let records = state.learned_records.get("gdps-single");
            records.map(|records| records[0].as_str().to_owned())
        };
        assert_eq!(learned(&state).as_deref(), Some(record));
        let health = super::effective_health(&state);
        let level = health.iter().find(|h| h.id == "gdps-single").unwrap();
        assert_eq!(level.status, super::CollectionStatus::Degraded);
        let reason = level.error.as_deref().unwrap();
        assert_eq!(reason, "connecting to WIS2 broker");

        let request = axum::http::Request::builder()
            .uri("/collections/gdps-single/position?coords=POINT(10%2050)&parameter-name=t")
            .body(axum::body::Body::empty())
            .unwrap();
        let app = api_edr::router(state.edr.clone());
        let response = tower::ServiceExt::oneshot(app, request).await.unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await;
        let coverage: serde_json::Value = serde_json::from_slice(&body.unwrap()).unwrap();
        let values = coverage["ranges"]["t"]["values"].as_array().unwrap();
        assert_eq!(values.len(), 2, "{coverage}");

        write("v2");
        super::do_reload(&state).unwrap();
        assert_eq!(learned(&state).as_deref(), Some(record), "rebuilt");
        for engine in state.grib_engines.read().unwrap().iter() {
            engine.shutdown();
        }
    }

    #[test]
    fn ops_listen_reload_warning_asks_for_a_restart_only_on_change() {
        let a = Some("127.0.0.1:9000");
        assert_eq!(super::ops_listen_reload_warning(a, a), None);
        assert_eq!(super::ops_listen_reload_warning(None, None), None);
        for (live, wanted) in [(a, Some("127.0.0.1:9001")), (a, None), (None, a)] {
            let warning = super::ops_listen_reload_warning(live, wanted).unwrap();
            assert!(warning.contains("restart to apply"), "{warning}");
        }
    }

    #[test]
    fn state_dir_reload_warning_asks_for_a_restart_only_on_change() {
        use std::path::Path;
        let a = Some(Path::new("/var/lib/mc"));
        assert_eq!(super::state_dir_reload_warning(a, a), None);
        assert_eq!(super::state_dir_reload_warning(None, None), None);
        for (live, wanted) in [(a, Some(Path::new("/srv/mc"))), (a, None), (None, a)] {
            let warning = super::state_dir_reload_warning(live, wanted).unwrap();
            assert!(warning.contains("restart to apply"), "{warning}");
        }
    }

    /// #1061: a postgis station list cut at `max_locations` stays `Ready` in
    /// the load snapshot and is degraded live, in `/health`, with the cap
    /// named. Since every `effective_health` call starts from that snapshot,
    /// a database outage afterwards reports itself instead of the cut, and
    /// recovery returns to the cut's reason. An unreachable database keeps a
    /// recorded boot error; `Ready` clears it.
    #[test]
    fn postgis_live_health_degrades_a_truncated_station_list() {
        use super::{
            apply_postgis_live_health, postgis_load_status, CollectionHealth, CollectionStatus,
        };
        use engine_postgis::{LiveHealth, LocationsCut};
        let entry = |(status, error): (CollectionStatus, Option<String>)| CollectionHealth {
            id: "obs".into(),
            engine_type: "postgis".into(),
            status,
            error,
        };
        let live = |snapshot: &CollectionHealth, verdict| {
            let mut h = snapshot.clone();
            apply_postgis_live_health(&mut h, verdict);
            (h.status, h.error)
        };
        let unreachable = (
            CollectionStatus::Degraded,
            Some("database unreachable (health ping failed)".to_string()),
        );

        for cut in [LocationsCut::Stations, LocationsCut::Registry] {
            let verdict = LiveHealth::LocationsTruncated {
                max_locations: 200_000,
                cut,
            };
            let reason = cut.reason(200_000);
            assert!(reason.contains("max_locations = 200000"), "{reason}");
            // Load and reload: still served, so `Ready` in the snapshot.
            let snapshot = entry(postgis_load_status(Some(verdict)));
            assert_eq!(snapshot.status, CollectionStatus::Ready);
            assert_eq!(snapshot.error, None);
            assert_eq!(
                live(&snapshot, verdict),
                (CollectionStatus::Degraded, Some(reason.clone()))
            );
            // The database goes down: the outage is the reason shown.
            assert_eq!(live(&snapshot, LiveHealth::Unreachable), unreachable);
            // It comes back with the list still cut.
            assert_eq!(
                live(&snapshot, verdict),
                (CollectionStatus::Degraded, Some(reason.clone()))
            );
            // A boot refresh error is replaced: the refresh that cut the
            // list succeeded later.
            let failed_boot = entry((
                CollectionStatus::Degraded,
                Some("metadata refresh failed".to_string()),
            ));
            assert_eq!(
                live(&failed_boot, verdict),
                (CollectionStatus::Degraded, Some(reason))
            );
        }

        assert_eq!(
            postgis_load_status(Some(LiveHealth::Unreachable)),
            unreachable
        );
        for verdict in [None, Some(LiveHealth::Ready)] {
            assert_eq!(
                postgis_load_status(verdict),
                (CollectionStatus::Ready, None)
            );
        }

        for verdict in [LiveHealth::ValidationPending, LiveHealth::SchemaInvalid] {
            let expected = (CollectionStatus::Degraded, verdict.degraded_reason());
            assert_eq!(postgis_load_status(Some(verdict)), expected);
            let snapshot = entry((CollectionStatus::Ready, None));
            assert_eq!(live(&snapshot, verdict), expected);
        }

        let failed_boot = entry((
            CollectionStatus::Degraded,
            Some("metadata refresh failed".to_string()),
        ));
        assert_eq!(
            live(&failed_boot, LiveHealth::Unreachable),
            (
                CollectionStatus::Degraded,
                Some("metadata refresh failed".to_string())
            )
        );
        assert_eq!(
            live(&failed_boot, LiveHealth::Ready),
            (CollectionStatus::Ready, None)
        );
    }

    /// #990 harness: one file-fed CAP collection (live `Ready` once its
    /// source loaded) and one WIS2-fed one (live `Degraded` while no broker
    /// session exists; tests run no poll loop).
    fn live_health_state() -> (tempfile::TempDir, super::AdminState) {
        let fixture = concat!(env!("CARGO_MANIFEST_DIR"), "/../../testdata/cap");
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            format!(
                "[server]\nhost = \"127.0.0.1\"\nport = 8000\n\
                 [[collections]]\nid = \"cap-file\"\ntitle = \"t\"\ndescription = \"d\"\n\
                 engine_type = \"cap\"\napis = [\"features\"]\n\
                 [collections.cap]\ndata_path = \"{fixture}\"\n\
                 [[collections]]\nid = \"cap-wis2\"\ntitle = \"t\"\ndescription = \"d\"\n\
                 engine_type = \"cap\"\napis = [\"features\"]\n\
                 [collections.cap]\n[collections.cap.wis2]\n\
                 topics = [\"cache/a/wis2/test/data/core/weather/advisories-warnings\"]\n"
            ),
        )
        .unwrap();
        let state = crate::watcher::tests::build_state(&config_path);
        (dir, state)
    }

    /// Overwrite one entry of the load/reload snapshot — what the boot
    /// recorded before the engine's live status moved on.
    fn set_snapshot(
        state: &super::AdminState,
        id: &str,
        status: super::CollectionStatus,
        error: Option<&str>,
    ) {
        let mut health = state.health.write().unwrap();
        let h = health.iter_mut().find(|h| h.id == id).unwrap();
        h.status = status;
        h.error = error.map(str::to_string);
    }

    async fn health_json(state: &super::AdminState) -> serde_json::Value {
        use axum::response::IntoResponse;
        let response = super::health_handler(
            axum::extract::State(state.clone()),
            api_common::JsonQuery(Default::default()),
        )
        .await
        .into_response();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 1_000_000)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    fn health_status<'a>(json: &'a serde_json::Value, id: &str) -> &'a str {
        json["collections"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["id"] == id)
            .unwrap_or_else(|| panic!("no /health entry for {id}"))["status"]
            .as_str()
            .unwrap()
    }

    fn counts(total: i64, healthy: i64, degraded: i64, failed: i64) -> super::HealthCounts {
        super::HealthCounts {
            total,
            healthy,
            degraded,
            failed,
            loading: 0,
        }
    }

    /// `/health` serializes exactly the [`super::effective_health`] entries.
    fn assert_health_matches(json: &serde_json::Value, effective: &[super::CollectionHealth]) {
        let entries = json["collections"].as_array().unwrap();
        assert_eq!(entries.len(), effective.len());
        for (entry, h) in entries.iter().zip(effective) {
            assert_eq!(entry["id"], h.id.as_str());
            assert_eq!(entry["status"], serde_json::to_value(h.status).unwrap());
            let error = match h.status {
                super::CollectionStatus::Failed => h.error.as_deref().map(super::load_error_class),
                _ => h.error.as_deref(),
            };
            assert_eq!(entry.get("error").and_then(|e| e.as_str()), error);
        }
    }

    /// #586: `/health` is public, so a failed collection shows the class of
    /// its load error, never its text, which stays in the state for the
    /// authenticated reload's answer. A degraded one's reason is shown.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn health_shows_a_failed_loads_class_not_its_error() {
        use super::CollectionStatus::{Degraded, Failed};
        let (_dir, state) = live_health_state();
        let secret = "/srv/internal/obs.csv on db.internal";
        state.health.write().unwrap().push(super::CollectionHealth {
            id: "broken".into(),
            engine_type: "csv".into(),
            status: Failed,
            error: Some(format!("IO error: {secret}: permission denied")),
        });
        set_snapshot(&state, "cap-wis2", Degraded, Some("a reason"));
        let json = health_json(&state).await;
        assert!(!json.to_string().contains("internal"), "{json}");
        let entries = json["collections"].as_array().unwrap();
        let broken = entries.iter().find(|c| c["id"] == "broken").unwrap();
        assert_eq!(broken["status"], "failed");
        assert_eq!(broken["error"], "source could not be read");
        assert!(super::effective_health(&state)
            .iter()
            .any(|h| h.error.as_deref().is_some_and(|e| e.contains(secret))));
    }

    /// The classes follow `DataServerError`'s own messages, and any other
    /// text has the one that says nothing.
    #[test]
    fn a_load_error_has_a_fixed_class() {
        use ds_core::error::DataServerError as E;
        let s = || "x: y".to_string();
        for (error, class) in [
            (E::Config(s()).to_string(), "invalid configuration"),
            (E::Unavailable(s()).to_string(), "source unavailable"),
            (E::Storage(s()).to_string(), "source could not be read"),
            (
                E::Io(std::io::Error::other("x")).to_string(),
                "source could not be read",
            ),
            (E::Engine(s()).to_string(), "failed to load"),
            (s(), "failed to load"),
            (String::new(), "failed to load"),
        ] {
            assert_eq!(super::load_error_class(&error), class, "{error}");
        }
    }

    /// #990: a collection degraded in the boot snapshot whose engine now
    /// reports live `Ready` is counted healthy by the `/metrics` gauges, and
    /// `/health` agrees.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn health_gauges_count_boot_degraded_collection_live_ready() {
        use super::{CollectionStatus, HealthCounts};
        let (_dir, state) = live_health_state();
        assert_eq!(state.cap_engines.read().unwrap().len(), 2);
        // The WIS2 collection is degraded at load (no broker session yet);
        // the file-fed one is recorded degraded as if its first load failed.
        set_snapshot(
            &state,
            "cap-file",
            CollectionStatus::Degraded,
            Some("initial load failed (will retry on poll)"),
        );
        // What the gauges reported before #990: the snapshot alone.
        assert_eq!(
            HealthCounts::of(&state.health.read().unwrap()),
            counts(2, 0, 2, 0)
        );

        let effective = super::effective_health(&state);
        let file = effective.iter().find(|h| h.id == "cap-file").unwrap();
        assert_eq!(
            (file.status, file.error.as_deref()),
            (CollectionStatus::Ready, None)
        );
        assert_eq!(super::refresh_health_gauges(&state), counts(2, 1, 1, 0));

        let json = health_json(&state).await;
        assert_eq!(health_status(&json, "cap-file"), "ready");
        assert_health_matches(&json, &effective);
        // The overlay never writes back into the recorded snapshot.
        let snapshot = state.health.read().unwrap();
        let file = snapshot.iter().find(|h| h.id == "cap-file").unwrap();
        assert_eq!(file.status, CollectionStatus::Degraded);
    }

    /// #990: a collection recorded ready whose engine now reports live
    /// `Degraded` is counted degraded by the gauges, and `/health` agrees.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn health_gauges_count_live_degraded_collection() {
        use super::{CollectionStatus, HealthCounts};
        let (_dir, state) = live_health_state();
        set_snapshot(&state, "cap-wis2", CollectionStatus::Ready, None);
        assert_eq!(
            HealthCounts::of(&state.health.read().unwrap()),
            counts(2, 2, 0, 0)
        );

        let effective = super::effective_health(&state);
        let wis2 = effective.iter().find(|h| h.id == "cap-wis2").unwrap();
        assert_eq!(
            (wis2.status, wis2.error.as_deref()),
            (
                CollectionStatus::Degraded,
                Some("connecting to WIS2 broker")
            )
        );
        assert_eq!(super::refresh_health_gauges(&state), counts(2, 1, 1, 0));

        let json = health_json(&state).await;
        assert_eq!(health_status(&json, "cap-wis2"), "degraded");
        assert_eq!(json["status"], "degraded");
        assert_health_matches(&json, &effective);
    }

    /// #990: a collection without a live engine (failed at load) keeps its
    /// snapshot status in both views — the overlay only replaces what an
    /// engine reports.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn health_gauges_keep_snapshot_without_live_engine() {
        use super::{CollectionHealth, CollectionStatus};
        let (_dir, state) = live_health_state();
        state.health.write().unwrap().push(CollectionHealth {
            id: "gone".into(),
            engine_type: "cap".into(),
            status: CollectionStatus::Failed,
            error: Some("config error".into()),
        });
        assert_eq!(super::refresh_health_gauges(&state), counts(3, 1, 1, 1));
        let json = health_json(&state).await;
        assert_eq!(health_status(&json, "gone"), "failed");
        assert_eq!(health_status(&json, "cap-file"), "ready");
        assert_eq!(health_status(&json, "cap-wis2"), "degraded");
    }

    /// #1007 harness: a local GeoTIFF and a QueryData collection over the
    /// committed fixtures, with the time of the newest data each serves:
    /// the GeoTIFF's newest timestep and the QueryData run's origin time.
    /// Also `age-empty`, a GeoTIFF collection over an empty directory, which
    /// holds no data (#1055). #1375: `interval-geotiff`, three 5-minute
    /// timesteps (copies of the fixture), `interval-override` over the same
    /// files with `expected_interval = "PT15M"`, `interval-netcdf`, the MEPS
    /// fixture's 06Z and 09Z runs, and `expected_interval = "PT6H"` on the
    /// single QueryData run.
    fn data_age_state() -> (
        tempfile::TempDir,
        super::AdminState,
        [(&'static str, chrono::DateTime<chrono::Utc>); 3],
    ) {
        let testdata = concat!(env!("CARGO_MANIFEST_DIR"), "/../../testdata");
        let dir = tempfile::tempdir().unwrap();
        let empty = dir.path().join("empty");
        std::fs::create_dir(&empty).unwrap();
        let steps = dir.path().join("steps");
        std::fs::create_dir(&steps).unwrap();
        for minute in ["30", "35", "40"] {
            std::fs::copy(
                format!("{testdata}/radar-tm35fin/radar_tm35_20260406T0640Z.tif"),
                steps.join(format!("radar_tm35_20260406T06{minute}Z.tif")),
            )
            .unwrap();
        }
        let geotiff = |id: &str, path: &std::path::Path, extra: &str| {
            format!(
                "[[collections]]\nid = \"{id}\"\ntitle = \"t\"\ndescription = \"d\"\n\
                 data_path = \"{}\"\nengine_type = \"geotiff\"\n\
                 apis = [\"wms\"]\n{extra}\
                 [collections.geotiff]\nfilename_template = \"radar_tm35_%Y%m%dT%H%MZ.tif\"\n\
                 parameter = \"reflectivity\"\nunit = \"dBZ\"\n",
                path.display()
            )
        };
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            format!(
                "[server]\nhost = \"127.0.0.1\"\nport = 8000\n{}{}{}{}\
                 [[collections]]\nid = \"age-querydata\"\ntitle = \"t\"\ndescription = \"d\"\n\
                 data_path = \"{testdata}/ecmwf-kenya\"\nengine_type = \"querydata\"\n\
                 apis = [\"edr\"]\nexpected_interval = \"PT6H\"\n\
                 [[collections]]\nid = \"interval-netcdf\"\ntitle = \"t\"\ndescription = \"d\"\n\
                 engine_type = \"netcdf\"\napis = [\"edr\"]\n\
                 [collections.netcdf]\ndata_path = \"{testdata}/meps-netcdf\"\n\
                 filename_template = \"meps_sfc_{{lead}}_%Y%m%dT{{run}}Z.nc\"\n",
                geotiff("age-empty", &empty, ""),
                geotiff(
                    "age-geotiff",
                    std::path::Path::new(&format!("{testdata}/radar-tm35fin")),
                    ""
                ),
                geotiff("interval-geotiff", &steps, ""),
                geotiff(
                    "interval-override",
                    &steps,
                    "expected_interval = \"PT15M\"\n"
                ),
            ),
        )
        .unwrap();
        let state = crate::watcher::tests::build_state(&config_path);
        let utc = |s: &str| {
            chrono::DateTime::parse_from_rfc3339(s)
                .unwrap()
                .with_timezone(&chrono::Utc)
        };
        let newest = [
            ("age-geotiff", utc("2026-04-06T06:40:00Z")),
            ("age-querydata", utc("2026-04-04T06:00:00Z")),
            ("interval-geotiff", utc("2026-04-06T06:40:00Z")),
        ];
        (dir, state, newest)
    }

    /// The collection ids of [`data_age_state`].
    const DATA_AGE_IDS: [&str; 6] = [
        "age-empty",
        "age-geotiff",
        "interval-geotiff",
        "interval-override",
        "age-querydata",
        "interval-netcdf",
    ];

    /// The series of the per-collection gauge `family` in `/metrics` of
    /// `ids`, by collection.
    fn collection_series(family: &str, ids: &[&str]) -> std::collections::BTreeMap<String, i64> {
        use super::Encoder as _;
        let mut text = Vec::new();
        super::TextEncoder::new()
            .encode(&super::REGISTRY.gather(), &mut text)
            .unwrap();
        let prefix = format!("{family}{{collection=\"");
        String::from_utf8(text)
            .unwrap()
            .lines()
            .filter_map(|line| {
                let rest = line.strip_prefix(prefix.as_str())?;
                let (id, value) = rest.split_once("\"} ")?;
                ids.contains(&id)
                    .then(|| (id.to_owned(), value.parse().unwrap()))
            })
            .collect()
    }

    /// The data age gauges as a refresh from `state` sets them: what it
    /// returns, and the `collection_data_age_seconds`, `collection_has_data`,
    /// `collection_expected_interval_seconds` and
    /// `collection_expected_delay_seconds` series of [`DATA_AGE_IDS`].
    fn refreshed(
        state: &super::AdminState,
    ) -> (
        Vec<super::DataAge>,
        [std::collections::BTreeMap<String, i64>; 4],
    ) {
        refreshed_of(state, &DATA_AGE_IDS)
    }

    /// [`refreshed`] for the series of `ids`. Under the refresh lock:
    /// another test's refresh (each scrape and reload runs one) from its own
    /// state would remove these collections' series before they were read.
    fn refreshed_of(
        state: &super::AdminState,
        ids: &[&str],
    ) -> (
        Vec<super::DataAge>,
        [std::collections::BTreeMap<String, i64>; 4],
    ) {
        let mut reported = super::DATA_AGE_REPORTED
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let set = super::refresh_data_age_gauge_locked(state, &mut reported);
        let series = [
            "collection_data_age_seconds",
            "collection_has_data",
            "collection_expected_interval_seconds",
            "collection_expected_delay_seconds",
        ]
        .map(|family| collection_series(family, ids));
        (set, series)
    }

    /// #1007: `/health` `data_age_secs` and the `collection_data_age_seconds`
    /// gauge are now minus the newest data the collection serves, not the
    /// time since its last poll, which `poll_age_secs` reports; a
    /// collection that leaves the registry drops its series. #1055: every
    /// collection of those engines has a `collection_has_data` series, 0
    /// for one without data, which has no age. #1375:
    /// `collection_expected_interval_seconds` is the spacing of the timeline
    /// the age is measured on, an observation's timesteps and a forecast's
    /// runs, or the collection's `expected_interval`; none below two
    /// timesteps without one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn data_age_is_the_newest_data_in_health_and_the_gauge() {
        let (_dir, state, newest) = data_age_state();
        assert_eq!(state.geotiff_engines.read().unwrap().len(), 4);
        assert_eq!(state.querydata_engines.read().unwrap().len(), 1);
        assert_eq!(state.netcdf_engines.read().unwrap().len(), 1);

        let before = chrono::Utc::now();
        let json = health_json(&state).await;
        let (set, [series, has_data, intervals, _]) = refreshed(&state);
        let after = chrono::Utc::now();

        for (id, time) in newest {
            // Read between `before` and `after`, so within these bounds.
            let ages = (before - time).num_seconds()..=(after - time).num_seconds();
            let entry = json["collections"]
                .as_array()
                .unwrap()
                .iter()
                .find(|c| c["id"] == id)
                .unwrap_or_else(|| panic!("no /health entry for {id}"));
            let data_age = entry["data_age_secs"].as_i64().unwrap();
            assert!(ages.contains(&data_age), "{id}: data_age_secs {data_age}");
            // Both engines loaded moments ago: that is the poll age.
            let poll_age = entry["poll_age_secs"].as_i64().unwrap();
            assert!(
                (0..60).contains(&poll_age),
                "{id}: poll_age_secs {poll_age}"
            );

            let gauge = set.iter().find(|a| a.id == id).and_then(|a| a.age);
            assert!(
                gauge.is_some_and(|age| ages.contains(&age)),
                "{id}: {gauge:?}"
            );
            assert_eq!(series.get(id).copied(), gauge, "{id} in /metrics");
        }

        // The spacing of the newest timesteps or runs, or the override; the
        // single GeoTIFF timestep has none.
        let expected = [
            ("age-empty", None),
            ("age-geotiff", None),
            ("interval-geotiff", Some(300)),
            ("interval-override", Some(15 * 60)),
            ("age-querydata", Some(6 * 3600)),
            ("interval-netcdf", Some(3 * 3600)),
        ];
        for (id, interval) in expected {
            let listed = set.iter().find(|a| a.id == id);
            assert_eq!(listed.and_then(|a| a.expected_interval), interval, "{id}");
            assert_eq!(intervals.get(id).copied(), interval, "{id}: {intervals:?}");
        }
        assert_eq!(set.len(), expected.len(), "{set:?}");

        // The collection without data: no age anywhere, `collection_has_data`
        // 0 where the others have 1.
        let empty = json["collections"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["id"] == "age-empty")
            .expect("a /health entry for age-empty");
        assert!(empty["data_age_secs"].is_null(), "{empty}");
        assert!(
            set.iter().any(|a| a.id == "age-empty" && a.age.is_none()),
            "{set:?}"
        );
        assert!(!series.contains_key("age-empty"), "{series:?}");
        for (id, flag) in [
            ("age-empty", 0),
            ("age-geotiff", 1),
            ("age-querydata", 1),
            ("interval-netcdf", 1),
        ] {
            assert_eq!(has_data.get(id), Some(&flag), "{id}: {has_data:?}");
        }

        // A reload removes the GeoTIFF collections: their series go with
        // them, the others stay.
        state.geotiff_engines.write().unwrap().clear();
        let (set, [series, has_data, intervals, _]) = refreshed(&state);
        assert_eq!(
            set.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(),
            ["age-querydata", "interval-netcdf"]
        );
        let ids =
            |m: &std::collections::BTreeMap<String, i64>| m.keys().cloned().collect::<Vec<_>>();
        assert_eq!(ids(&series), ["age-querydata", "interval-netcdf"]);
        assert_eq!(ids(&has_data), ["age-querydata", "interval-netcdf"]);
        assert_eq!(
            intervals,
            [
                ("age-querydata".to_owned(), 6 * 3600),
                ("interval-netcdf".to_owned(), 3 * 3600)
            ]
            .into()
        );
    }

    /// #1389: `collection_expected_delay_seconds` times only the arrivals
    /// the server observed. What every engine held at the first observation
    /// is a baseline, so no collection has a series after boot; each run a
    /// NetCDF poll finds is an arrival, its delay the observation minus its
    /// reference time, and the gauge is their median from the first on; a
    /// GeoTIFF engine rebuilt over a newer file is a new baseline; a
    /// collection a reload removed loses its series.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn delivery_delay_counts_only_observed_arrivals() {
        let testdata = concat!(env!("CARGO_MANIFEST_DIR"), "/../../testdata");
        let dir = tempfile::tempdir().unwrap();
        let (meps, radar) = (dir.path().join("meps"), dir.path().join("radar"));
        std::fs::create_dir(&meps).unwrap();
        std::fs::create_dir(&radar).unwrap();
        let copy = |from: &str, to: std::path::PathBuf| {
            std::fs::copy(format!("{testdata}/{from}"), to).unwrap();
        };
        let run = |hour: &str| format!("meps_sfc_00_20261015T{hour}Z.nc");
        copy(&format!("meps-netcdf/{}", run("06")), meps.join(run("06")));
        let frame = "radar-tm35fin/radar_tm35_20260406T0640Z.tif";
        copy(frame, radar.join("radar_tm35_20260406T0630Z.tif"));
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            format!(
                "[server]\nhost = \"127.0.0.1\"\nport = 8000\n\
                 [[collections]]\nid = \"delay-netcdf\"\ntitle = \"t\"\ndescription = \"d\"\n\
                 engine_type = \"netcdf\"\napis = [\"edr\"]\n\
                 [collections.netcdf]\ndata_path = \"{}\"\n\
                 filename_template = \"meps_sfc_{{lead}}_%Y%m%dT{{run}}Z.nc\"\n\
                 [[collections]]\nid = \"delay-geotiff\"\ntitle = \"t\"\ndescription = \"d\"\n\
                 data_path = \"{}\"\nengine_type = \"geotiff\"\napis = [\"wms\"]\n\
                 [collections.geotiff]\nfilename_template = \"radar_tm35_%Y%m%dT%H%MZ.tif\"\n\
                 parameter = \"reflectivity\"\nunit = \"dBZ\"\n",
                meps.display(),
                radar.display()
            ),
        )
        .unwrap();
        const IDS: [&str; 2] = ["delay-netcdf", "delay-geotiff"];
        let delays = |state: &super::AdminState| {
            let (set, [.., series]) = refreshed_of(state, &IDS);
            let listed: std::collections::BTreeMap<String, i64> = set
                .into_iter()
                .filter_map(|a| Some((a.id, a.expected_delay?)))
                .collect();
            assert_eq!(listed, series, "the gauge is what the refresh lists");
            series
        };
        let state = crate::watcher::tests::build_state(&config_path);

        // Boot: what the engines hold was not seen arriving.
        super::observe_delivery(&state);
        super::observe_delivery(&state);
        assert_eq!(delays(&state), std::collections::BTreeMap::new());

        // Runs 07Z to 11Z arrive, an hour apart, each found by a poll: the
        // fixture's 06Z lead 00 with its reference and valid time moved, the
        // two f64 seconds the file stores them as.
        let fixture = std::fs::read(format!("{testdata}/meps-netcdf/{}", run("06"))).unwrap();
        let six = chrono::DateTime::parse_from_rfc3339("2026-10-15T06:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let netcdf = state.netcdf_engines.read().unwrap()[0].clone();
        let arrivals = 5;
        let mut timed = Vec::new();
        for hours in 1..=arrivals {
            let reference_time = six + chrono::Duration::hours(hours);
            let (from, to) = (
                (six.timestamp() as f64).to_le_bytes(),
                (reference_time.timestamp() as f64).to_le_bytes(),
            );
            let mut bytes = fixture.clone();
            let stored: Vec<usize> = (0..bytes.len() - 8)
                .filter(|&i| bytes[i..i + 8] == from)
                .collect();
            assert_eq!(stored.len(), 2, "the run and the valid time");
            for i in stored {
                bytes[i..i + 8].copy_from_slice(&to);
            }
            let name = run(&format!("{:02}", 6 + hours));
            std::fs::write(meps.join(name), bytes).unwrap();
            netcdf.poll_once();
            let before = chrono::Utc::now();
            super::observe_delivery(&state);
            let after = chrono::Utc::now();
            timed.push(
                (before - reference_time).num_seconds()..=(after - reference_time).num_seconds(),
            );
            // Each later run is an hour less late, so the median, the
            // larger middle one, is the delay of the run ⌈n/2⌉ of the n.
            let observed = delays(&state);
            let delay = observed["delay-netcdf"];
            let median = &timed[(timed.len() - 1) / 2];
            assert!(
                median.contains(&delay),
                "{hours}: {delay} not in {median:?}"
            );
            assert_eq!(observed.len(), 1, "{observed:?}");
        }
        let delay = delays(&state)["delay-netcdf"];

        // A reload rebuilds the GeoTIFF collection, whose new engine scans a
        // frame that arrived meanwhile: a baseline, not a delay.
        copy(frame, radar.join("radar_tm35_20260406T0635Z.tif"));
        let rebuilt = crate::watcher::tests::build_state(&config_path);
        let geotiff = std::mem::take(&mut *rebuilt.geotiff_engines.write().unwrap());
        *state.geotiff_engines.write().unwrap() = geotiff;
        super::observe_delivery(&state);
        assert_eq!(delays(&state), [("delay-netcdf".to_owned(), delay)].into());

        // A reload removes the NetCDF collection.
        state.netcdf_engines.write().unwrap().clear();
        super::observe_delivery(&state);
        assert_eq!(delays(&state), std::collections::BTreeMap::new());
    }
}

/// Station-grid terrain and mask wiring (#1206), in a file of its own.
#[cfg(test)]
#[path = "station_grid_corrections_tests.rs"]
mod station_grid_corrections_tests;

/// PVOL source observability (#193), in a file of its own.
#[cfg(test)]
#[path = "pvol_metrics_tests.rs"]
mod pvol_metrics_tests;

/// PVOL sites registered after the load (#1462), in a file of its own.
#[cfg(test)]
#[path = "pvol_registration_tests.rs"]
mod pvol_registration_tests;

/// The reload lock's lifetime (#1402), in a file of its own.
#[cfg(test)]
#[path = "reload_lock_tests.rs"]
mod reload_lock_tests;

/// Failing nowcast generations in `/health` (#1616), in a file of its own.
#[cfg(test)]
#[path = "nowcast_health_tests.rs"]
mod nowcast_health_tests;
