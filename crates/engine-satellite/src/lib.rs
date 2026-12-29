//! Geostationary satellite imagery (#819): GOES-R ABI, Himawari ISatSS and
//! GK2A AMI NetCDF-4 scans, and NOAA's GMGSI global mosaic, served through
//! WMS, OGC API Maps, Tiles and EDR.
//!
//! One collection is one satellite and sector (or one mosaic); each
//! configured product (an ABI band, or an L2 field such as cloud top
//! temperature) is a parameter with its own time axis. The poll loop lists
//! the source, downloads each new scan whole and keeps it in memory
//! ([`cache::FRAMES`]) for as long as it is in the time window; renders
//! decode only the blocks they touch ([`cache::STRIPS`]) or, zoomed out,
//! sample the overview built at ingest.

mod ami;
#[cfg(test)]
mod budget_tests;
mod cache;
mod frame;
mod mercator;
mod naming;
pub mod read_budget;
mod render;
mod source;

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwap;
use chrono::{DateTime, Utc};
use ds_cache::plan::{CacheDemand, DemandSlot, Scope};
use ds_cache::CacheEntry;
use ds_core::config::SatelliteConfig;
use ds_core::edr_engine::EdrEngine;
use ds_core::error::DataServerError;
use ds_core::feature::{parse_area_coords, parse_point_coords};
use ds_core::map_engine::{
    select_common_time, CompositeDef, MapEngine, OutputCrs, ParameterInfo, RasterInfo, RasterTile,
};
use ds_core::model::{
    CoverageResponse, DomainDescription, LocationSnapshot, NdArray, ParameterDescription,
    ParameterDescriptions, QueryResult, ValuePrecision,
};
use ds_core::native_grid::NativeGrid;
use ds_core::resample::ProjectionGrid;
use ds_poll::{FirstTick, Shutdown};
use ds_storage::discovery::TimeWindow;
use ds_storage::object_store::path::Path as ObjectPath;

pub use cache::{
    frame_metrics, frame_reingests, resize_frame_cache, resize_strip_cache, strip_metrics,
};

use cache::{BlockKey, FrameKey, FRAMES, STRIPS};
use frame::{Format, Frame, FrameOptions};
use naming::Naming;
use source::Source;

/// Scans downloaded per product per poll: new ones first, newest first,
/// then in-window scans the cache evicted ([`SatelliteEngine::keep_resident`]).
/// Bootstrapping a window of many scans spreads over a few polls instead of
/// one long sequential download (Critical Rule 9).
const MAX_INGEST_PER_POLL: usize = 4;

/// Time one poll may spend ingesting new scans (#1055), as long as the
/// GeoTIFF scan's metadata read budget: no ingest starts after it, and one
/// that started runs to its end, each file within the background fetch
/// budget. The scans left over wait for the next poll. Without it, a source
/// that stalls every body held one product for `MAX_INGEST_PER_POLL` ×
/// 120 s, and the catalog with every product's new scans waited for all of
/// them.
const INGEST_BUDGET: Duration = ds_storage::DataStore::BACKGROUND_TIMEOUT;

/// Scans one EDR query may download because the cache evicted them (a
/// 2 km full disk is ~25 MB): checked before the first fetch, so an
/// unfiltered query on a long catalog cannot chain sequential downloads
/// (Critical Rule 9).
const MAX_QUERY_FETCHES: usize = 8;

/// Pixels of image blocks one EDR query may decode, over all its products
/// and scans: 1024 full-width 2 km GOES-R strips (24 × 5424 pixels, ~0.7 ms
/// and ~260 KB each), or 70 GK2A 1375 × 1375 chunks. A position reads one
/// block per scan; an area the blocks its polygon's bbox covers, per product
/// grid.
const MAX_QUERY_PIXELS: u64 = 1024 * 24 * 5424;

/// The files of one scan: one, or a mosaic's tiles.
type Scan = Arc<[ObjectPath]>;

/// A scan the catalog serves: its files, the bytes a read of them reserves
/// ([`read_budget::scan_bytes`]), and the bytes its frame holds in
/// [`FRAMES`], measured when it was ingested.
#[derive(Debug, Clone)]
struct Held {
    paths: Scan,
    read_bytes: u64,
    weight: u64,
}

/// Bytes of the scans in a collection's time window, and of those held in
/// memory, from [`SatelliteEngine::frame_window`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameWindow {
    pub bytes: u64,
    pub resident_bytes: u64,
}

/// How long after its start a tiled scan is ingested even if tiles are
/// still missing: a Himawari full disk is published within ~9 minutes.
const TILED_SCAN_SETTLE: chrono::Duration = chrono::Duration::minutes(15);

/// Whether a tiled scan starting at `time` with `tiles` files listed is
/// complete enough to ingest: it has as many tiles as earlier scans had
/// (`expected`), a newer scan has started publishing, or it has settled.
/// Until then it may still be arriving, and a mosaic ingested early would
/// keep its holes.
fn tiled_scan_ready(
    time: DateTime<Utc>,
    tiles: usize,
    expected: Option<usize>,
    newest: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> bool {
    expected.is_some_and(|n| tiles >= n)
        || newest.is_some_and(|t| t > time)
        || now - time >= TILED_SCAN_SETTLE
}

/// One configured product, served as one parameter.
struct Product {
    parameter: Arc<str>,
    variable: String,
    format: Format,
    naming: Naming,
    /// Packed validity for files that declare none (ISatSS).
    valid_fallback: Option<(i32, i32)>,
    /// What recognising the grid of a scan inflates besides its files.
    grid_bytes: u64,
}

/// A consistent snapshot of what is served, swapped whole by each poll.
struct Catalog {
    /// Per product (config order): scan start → files.
    frames: Vec<BTreeMap<DateTime<Utc>, Held>>,
    /// Bytes of every scan in `frames`: what the collection needs resident.
    window_bytes: u64,
    /// Per product: its scan starts, for `parameter_times` (O(1)).
    times: Vec<Arc<[DateTime<Utc>]>>,
    /// Per composite: the scans every one of its bands has, for
    /// `parameter_times` (O(1)). Rebuilt with the snapshot, so it follows
    /// every ingest and eviction.
    composite_times: Vec<Arc<[DateTime<Utc>]>>,
    /// Per product: the CRS84 extent of its grid, from its first scan.
    extents: Vec<Option<[f64; 4]>>,
    /// Per product: its grid, from its first scan.
    grids: Vec<Option<NativeGrid>>,
    info: Arc<RasterInfo>,
    /// When the last poll finished listing every product.
    polled_at: Option<DateTime<Utc>>,
}

pub struct SatelliteEngine {
    /// This instance's [`FrameKey::engine`]: the scans it ingested.
    engine: u64,
    collection_id: Arc<str>,
    /// `RasterInfo.native_crs`: `"geos"`, or `"EPSG:3857"` for GMGSI.
    native_crs: &'static str,
    source: Source,
    products: Vec<Product>,
    parameters: Vec<ParameterInfo>,
    /// `parameters` described, built once: collection metadata reads them
    /// per request (#1500).
    descriptions: Arc<ParameterDescriptions>,
    /// RGB composites served as their own layers, in config order.
    composites: Arc<[CompositeDef]>,
    /// Per composite: the product indices of its bands, in
    /// [`CompositeDef::parameters`] order.
    composite_bands: Vec<Vec<usize>>,
    window: Option<TimeWindow>,
    poll_interval: Duration,
    catalog: ArcSwap<Catalog>,
    /// What this collection's window needs of [`FRAMES`] (#1309), published
    /// by each poll.
    demand: DemandSlot,
    shutdown: Shutdown,
}

/// A product's EDR description: its configured title and unit.
fn describe(parameter: &ParameterInfo) -> ParameterDescription {
    ParameterDescription {
        label: parameter.title.clone(),
        unit: parameter.unit.clone(),
        observed_property: parameter.name.clone(),
        standard_name: None,
    }
}

/// The scan cache's demand rule (#1309), for every satellite collection.
const WINDOW_RULE: &str = "scans in each time window × scan bytes, summed over collections";

impl SatelliteEngine {
    /// Build the engine. No I/O: the poll loop's first, immediate tick lists
    /// the source and ingests the newest scans.
    pub fn new(collection_id: &str, config: &SatelliteConfig) -> Result<Self, DataServerError> {
        ds_core::config::validate_satellite(collection_id, config)?;
        let window = config
            .time_window
            .as_deref()
            .map(TimeWindow::parse)
            .transpose()?;
        let products: Vec<Product> = config
            .products
            .iter()
            .map(|p| Product {
                parameter: p.parameter.as_str().into(),
                variable: p.variable.clone(),
                format: match config.provider.as_str() {
                    "gk2a" => Format::AmiL1b,
                    _ => Format::Cf,
                },
                naming: match config.provider.as_str() {
                    "isatss" => Naming::isatss(
                        &p.product,
                        p.band.expect("validate_satellite requires an ISatSS band"),
                    ),
                    "gmgsi" => Naming::gmgsi(&p.product),
                    "gk2a" => {
                        let channel = p.band.and_then(ami::channel).expect(
                            "validate_satellite admits only GK2A_BANDS, each in ami::CHANNELS",
                        );
                        Naming::gk2a(&p.product, channel.file_channel, channel.file_resolution)
                    }
                    _ => Naming::goes_r(&p.product, p.band),
                },
                // ISatSS writes space as ~0 K and declares no fill or range:
                // below the packing offset is no measurement.
                valid_fallback: (config.provider == "isatss").then_some((0, i16::MAX as i32)),
                grid_bytes: if config.provider == "gmgsi" {
                    mercator::GMGSI_ARRAY_BYTES
                } else {
                    0
                },
            })
            .collect();
        let source = match (&config.data_path, &config.endpoint, &config.bucket) {
            (Some(path), _, _) => {
                let (store, base) = ds_storage::build_store(path)?;
                Source::Directory {
                    store: store.for_collection(collection_id),
                    base,
                }
            }
            (None, Some(endpoint), Some(bucket)) => {
                for product in &products {
                    product.naming.validate_window(window.as_ref())?;
                }
                Source::Bucket {
                    store: ds_storage::build_s3_store_from_parts(endpoint, bucket)?
                        .for_collection(collection_id),
                }
            }
            _ => unreachable!("validate_satellite requires a source"),
        };
        let parameters: Vec<ParameterInfo> = config
            .products
            .iter()
            .map(|p| ParameterInfo {
                name: p.parameter.clone(),
                title: p.title.clone(),
                unit: p.unit.clone(),
            })
            .collect();
        // GMGSI's global mosaic is a spherical-Mercator grid; every other
        // provider's is the satellite's view.
        let native_crs = if config.provider == "gmgsi" {
            "EPSG:3857"
        } else {
            "geos"
        };
        // A recipe resolves to the channels it stands for here, through the
        // same call `validate_satellite` checked it with.
        let composites: Arc<[CompositeDef]> = config
            .composites
            .iter()
            .map(|c| ds_core::config::satellite_composite_def(collection_id, config, c))
            .collect::<Result<_, _>>()?;
        let composite_bands: Vec<Vec<usize>> = composites
            .iter()
            .map(|def| {
                def.parameters()
                    .into_iter()
                    .map(|name| {
                        products
                            .iter()
                            .position(|p| &*p.parameter == name)
                            .expect("validate_satellite requires composites to read products")
                    })
                    .collect()
            })
            .collect();
        let descriptions = Arc::new(
            parameters
                .iter()
                .map(|p| (p.name.clone(), describe(p)))
                .collect(),
        );
        let empty = vec![BTreeMap::new(); products.len()];
        let catalog = Catalog::build(
            empty,
            &parameters,
            vec![None; products.len()],
            vec![None; products.len()],
            native_crs,
            &composite_bands,
        );
        Ok(Self {
            engine: cache::next_engine(),
            collection_id: collection_id.into(),
            native_crs,
            source,
            products,
            parameters,
            descriptions,
            composites,
            composite_bands,
            window,
            poll_interval: Duration::from_secs(config.poll_interval_secs),
            catalog: ArcSwap::from_pointee(catalog),
            demand: DemandSlot::new(
                "satellite_frame_cache",
                Scope::Engine("satellite"),
                collection_id,
            ),
            shutdown: Shutdown::new(),
        })
    }

    /// Poll until [`Self::shutdown`]. Run on the background poll runtime
    /// (Critical Rule 6): each tick does blocking listing and downloads.
    pub async fn poll_loop(&self) {
        let mut ticker = self
            .shutdown
            .ticker(self.poll_interval, FirstTick::Immediate);
        while ticker.tick().await {
            self.poll_once();
        }
        tracing::info!("[{}] satellite poll loop shutting down", self.collection_id);
    }

    pub fn shutdown(&self) {
        self.shutdown.shutdown();
    }

    pub fn collection_id(&self) -> &str {
        &self.collection_id
    }

    /// Live `/health` status: ready while every product has a scan and the
    /// source was listed recently.
    pub fn live_health(&self) -> Option<ds_core::health::LiveStatus> {
        use ds_core::health::LiveStatus;
        let catalog = self.catalog.load();
        let Some(polled_at) = catalog.polled_at else {
            return Some(LiveStatus::Degraded {
                reason: "waiting for the first poll",
            });
        };
        let stale_after = chrono::Duration::from_std(self.poll_interval * 5)
            .unwrap_or(chrono::Duration::MAX)
            .max(chrono::Duration::minutes(10));
        Some(if Utc::now() - polled_at > stale_after {
            LiveStatus::Degraded {
                reason: "polling the source has failed repeatedly",
            }
        } else if catalog.frames.iter().any(BTreeMap::is_empty) {
            LiveStatus::Degraded {
                reason: "a product has no scans in the time window",
            }
        } else {
            LiveStatus::Ready
        })
    }

    /// Age of the newest scan, for `/health`'s `data_age_secs`.
    pub fn data_age(&self) -> Option<chrono::Duration> {
        self.newest_time().map(|newest| Utc::now() - newest)
    }

    /// The newest scan start over every product, which [`Self::data_age`]
    /// is measured from; the server times its arrival for the
    /// `collection_expected_delay_seconds` gauge (#1389).
    pub fn newest_time(&self) -> Option<DateTime<Utc>> {
        self.catalog.load().info.times.last().copied()
    }

    /// The spacing of the newest scan starts, over every product as
    /// [`Self::data_age`] reads them, for the
    /// `collection_expected_interval_seconds` gauge (#1375):
    /// [`ds_core::health::expected_interval`]. `None` below two.
    pub fn expected_interval(&self) -> Option<chrono::Duration> {
        let catalog = self.catalog.load();
        ds_core::health::expected_interval(catalog.info.times.iter().rev().copied())
    }

    /// Every served scan start (the union over products), for `/health`.
    pub fn times(&self) -> Vec<DateTime<Utc>> {
        self.catalog.load().info.times.clone()
    }

    /// `(products with at least one scan, products, newest scan start, last
    /// completed poll)`, for `/health`.
    pub fn status(&self) -> (usize, usize, Option<DateTime<Utc>>, Option<DateTime<Utc>>) {
        let catalog = self.catalog.load();
        let with_data = catalog.frames.iter().filter(|f| !f.is_empty()).count();
        (
            with_data,
            self.products.len(),
            catalog.info.times.last().copied(),
            catalog.polled_at,
        )
    }

    /// List every product and drop the scans that left the window, from
    /// the catalog and from memory. Then ingest up to
    /// [`MAX_INGEST_PER_POLL`] new scans per product, newest first, within
    /// [`INGEST_BUDGET`], and spend what is left of the per-product cap on
    /// in-window scans the cache evicted ([`Self::keep_resident`]).
    pub fn poll_once(&self) {
        let now = Utc::now();
        let window = self.window.as_ref().map(|w| w.to_range(now));
        let old = self.catalog.load();
        let mut frames = old.frames.clone();
        let mut extents = old.extents.clone();
        let mut grids = old.grids.clone();
        let mut listings = source::Listings::new();
        // Per product: the new scans to ingest, newest first, or `None`
        // when listing it failed.
        let mut pending: Vec<Option<Vec<source::Found>>> = Vec::new();
        for (index, product) in self.products.iter().enumerate() {
            let known = |time| frames[index].contains_key(&time);
            let found = match self
                .source
                .list(&product.naming, window, known, &mut listings)
            {
                Ok(found) => found,
                Err(e) => {
                    tracing::warn!(
                        "[{}] listing '{}' failed (keeping its scans): {e}",
                        self.collection_id,
                        product.parameter
                    );
                    pending.push(None);
                    continue;
                }
            };
            if let Some((start, _)) = window {
                frames[index].retain(|time, _| *time >= start);
            }
            let known = &frames[index];
            // Evidence of a complete scan's tile count: the scans held and
            // those listed before the newest (which may still be arriving).
            let expected = known
                .values()
                .map(|held| held.paths.len())
                .chain(found.iter().rev().skip(1).map(|f| f.paths.len()))
                .max();
            let newest = found.last().map(|f| f.time);
            let mut new: Vec<_> = found
                .into_iter()
                .filter(|f| {
                    !known.contains_key(&f.time)
                        && (!product.naming.tiled()
                            || tiled_scan_ready(f.time, f.paths.len(), expected, newest, now))
                })
                .collect();
            new.reverse();
            new.truncate(MAX_INGEST_PER_POLL);
            pending.push(Some(new));
        }
        // Scans that left the window leave memory before new ones arrive,
        // so the room a new scan takes comes from a dead scan, not a live one.
        self.sweep(&frames);
        // The runtime's clock, so a test with paused time moves it too.
        let until = tokio::time::Instant::now() + INGEST_BUDGET;
        let mut deferred = 0;
        let mut downloads = vec![0; self.products.len()];
        for (index, new) in pending.iter().enumerate() {
            let Some(new) = new else {
                continue;
            };
            // Deferred scans keep their share of the cap, so the
            // re-downloads after the catalog never take their place.
            downloads[index] = new.len();
            for scan in new {
                if tokio::time::Instant::now() >= until {
                    deferred += 1;
                    continue;
                }
                let read_bytes =
                    read_budget::scan_bytes(scan.bytes, self.products[index].grid_bytes);
                match self.ingest(index, scan.time, &scan.paths, read_bytes) {
                    Ok(frame) => {
                        if extents[index].is_none() {
                            extents[index] = frame.extent();
                        }
                        if grids[index].is_none() {
                            // The scan's own grid: no EPSG code is stated,
                            // even GMGSI's Mercator is recognised (#1237).
                            grids[index] = NativeGrid::from_geo_transform(&frame.gt, None);
                        }
                        frames[index].insert(
                            scan.time,
                            Held {
                                paths: scan.paths.clone(),
                                read_bytes,
                                weight: frame.weight,
                            },
                        );
                    }
                    Err(e) => tracing::warn!(
                        "[{}] skipping {} scan {} ({} file(s) from {}): {e}",
                        self.collection_id,
                        self.products[index].parameter,
                        scan.time,
                        scan.paths.len(),
                        scan.paths[0]
                    ),
                }
            }
        }
        if deferred > 0 {
            tracing::warn!(
                "[{}] {deferred} new scan(s) left to the next poll: this poll spent over {}s \
                 ingesting",
                self.collection_id,
                INGEST_BUDGET.as_secs()
            );
        }
        let listed: Vec<bool> = pending.iter().map(Option::is_some).collect();
        let polled_at = if listed.iter().all(|&l| l) {
            Some(now)
        } else {
            old.polled_at
        };
        let added: usize = frames
            .iter()
            .zip(&old.frames)
            .map(|(new, old)| new.keys().filter(|t| !old.contains_key(t)).count())
            .sum();
        if added > 0 {
            tracing::info!(
                "[{}] ingested {added} scan(s); serving {}",
                self.collection_id,
                self.products
                    .iter()
                    .zip(&frames)
                    .map(|(p, f)| format!("{} ×{}", p.parameter, f.len()))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        let catalog = Arc::new(Catalog {
            polled_at,
            ..Catalog::build(
                frames,
                &self.parameters,
                extents,
                grids,
                self.native_crs,
                &self.composite_bands,
            )
        });
        self.catalog.store(catalog.clone());
        cache::record_window(self.engine, &self.collection_id, catalog.window_bytes);
        if let Some(short) = self.demand.publish(self.window_demand(&catalog)) {
            tracing::warn!("{short}");
        }
        self.keep_resident(&catalog, &listed, &downloads);
    }

    /// What `catalog`'s time window needs of [`FRAMES`] (#1309): the bytes
    /// of its scans, as ingested. Every satellite collection's together
    /// are the cache's demand; below it, scans in a window are evicted, and
    /// [`Self::keep_resident`] stops downloading them back.
    fn window_demand(&self, catalog: &Catalog) -> CacheDemand {
        let scans: u64 = catalog.frames.iter().map(|f| f.len() as u64).sum();
        CacheDemand::demand(
            catalog.window_bytes,
            WINDOW_RULE,
            "[memory.caches] satellite_frame",
        )
        .ahead()
        .input("products", self.products.len() as u64)
        .input("scans", scans)
        .input("scan_bytes", catalog.window_bytes / scans.max(1))
    }

    /// Remove from memory this engine's scans that `frames` does not hold:
    /// those that left the window, and any a request fetched again from an
    /// older snapshot after the previous sweep.
    fn sweep(&self, frames: &[BTreeMap<DateTime<Utc>, Held>]) {
        cache::sweep(self.engine, |key| {
            self.product_position(&key.parameter)
                .zip(DateTime::from_timestamp(key.time, 0))
                .is_some_and(|(index, time)| frames[index].contains_key(&time))
        });
    }

    /// Download again the in-window scans the cache evicted, newest first,
    /// within what each product's [`MAX_INGEST_PER_POLL`] has left after
    /// its new scans (`downloads`), so no request waits on them. A product
    /// whose listing just failed (`listed`) waits for the next poll.
    ///
    /// Only while the windows of every satellite collection fit
    /// `MC_SATELLITE_FRAME_CACHE_MB` ([`FRAMES`] is one shard, so then
    /// nothing in a window is evicted). Past that, a download would evict
    /// another in-window scan and the next poll would fetch that one back,
    /// forever. Then a scan is downloaded only into free room. The windows
    /// are the cache's demand, which the poll has just published: the plan
    /// says once, with the sizes, that they do not fit (#1309).
    fn keep_resident(&self, catalog: &Catalog, listed: &[bool], downloads: &[usize]) {
        let capacity = FRAMES.capacity_bytes();
        if capacity == 0 {
            // Retention is off: nothing downloaded would stay.
            return;
        }
        // Best effort across collections: each satellite collection polls on
        // its own task, and this check reads the shared totals without a
        // lock. Two polls near the limit can both see room and overshoot
        // it for a moment; the cache then evicts, and the next poll reads the
        // real weight again and stops re-downloading, so it cannot turn into
        // the fetch-evict loop this guard exists to prevent.
        let windows = cache::windows();
        let total: u64 = windows.iter().map(|(_, bytes)| bytes).sum();
        let fits = total <= capacity;
        for (index, scans) in catalog.frames.iter().enumerate() {
            let mut budget = if listed[index] {
                MAX_INGEST_PER_POLL.saturating_sub(downloads[index])
            } else {
                0
            };
            for (&time, held) in scans.iter().rev() {
                if FRAMES.contains_key(&self.frame_key(index, time)) {
                    continue;
                }
                if budget > 0 && (fits || FRAMES.weight() + held.weight <= capacity) {
                    budget -= 1;
                    self.reingest(index, time, held);
                }
            }
        }
    }

    /// Download one evicted scan again into the cache; whether it is held
    /// now. The scan's single-flight fill is claimed without counting a
    /// miss: a request fetching it at the same moment finishes that
    /// download, and the poll does not start a second one. Without room in
    /// [`read_budget::BUDGET`]'s background half now, the scan is left to
    /// the next poll, before the fill a request could wait on is claimed.
    fn reingest(&self, index: usize, time: DateTime<Utc>, held: &Held) -> bool {
        let Some(_permit) = read_budget::background(&read_budget::BUDGET, held.read_bytes) else {
            return false;
        };
        let key = self.frame_key(index, time);
        let guard = match FRAMES.get_value_or_guard_untracked(&key, Duration::ZERO) {
            CacheEntry::Vacant(guard) => guard,
            CacheEntry::Value(_) | CacheEntry::Timeout => return true,
        };
        // The request budget: a request for this scan waits on the fill
        // claimed above, so a stalled download must not hold it longer.
        match self.open(index, &held.paths, source::Reader::Request) {
            Ok(frame) => {
                let _ = guard.insert(Arc::new(frame));
                cache::count_reingest();
                true
            }
            Err(e) => {
                tracing::warn!(
                    "[{}] downloading evicted {} scan {time} again failed: {e}",
                    self.collection_id,
                    self.products[index].parameter
                );
                false
            }
        }
    }

    /// Bytes of the scans in the time window, and of those held in memory,
    /// for `/metrics`: O(scans), from the snapshot. Resident below the
    /// window means requests download scans.
    pub fn frame_window(&self) -> FrameWindow {
        let catalog = self.catalog.load();
        let resident_bytes = catalog
            .frames
            .iter()
            .enumerate()
            .flat_map(|(index, scans)| {
                scans
                    .iter()
                    .filter(move |(time, _)| FRAMES.contains_key(&self.frame_key(index, **time)))
            })
            .map(|(_, held)| held.weight)
            .sum();
        FrameWindow {
            bytes: catalog.window_bytes,
            resident_bytes,
        }
    }

    /// Download one scan, parse it and cache it, once `read_bytes` fit the
    /// background half of [`read_budget::BUDGET`]; without room the scan
    /// stays out of the catalog, so the next poll tries it again.
    fn ingest(
        &self,
        index: usize,
        time: DateTime<Utc>,
        scan: &Scan,
        read_bytes: u64,
    ) -> Result<Arc<Frame>, DataServerError> {
        let _permit = read_budget::background_wait(&read_budget::BUDGET, read_bytes)
            .ok_or(DataServerError::ResourceExhausted)?;
        // A new scan is not in the published catalog yet, so no request
        // waits on this download.
        let frame = Arc::new(self.open(index, scan, source::Reader::Ingest)?);
        FRAMES.insert(self.frame_key(index, time), frame.clone());
        Ok(frame)
    }

    /// Download a scan's files for `reader` ([`source::Source::fetch`]) and
    /// parse them.
    fn open(
        &self,
        index: usize,
        scan: &Scan,
        reader: source::Reader,
    ) -> Result<Frame, DataServerError> {
        let product = &self.products[index];
        let options = FrameOptions {
            format: product.format,
            variable: &product.variable,
            valid_fallback: product.valid_fallback,
        };
        Frame::open(self.source.fetch(scan, reader)?, options).map_err(DataServerError::Engine)
    }

    fn frame_key(&self, index: usize, time: DateTime<Utc>) -> FrameKey {
        FrameKey {
            engine: self.engine,
            collection: self.collection_id.clone(),
            parameter: self.products[index].parameter.clone(),
            time: time.timestamp(),
        }
    }

    /// The product a request names; `None` is the first.
    fn product_index(&self, parameter: Option<&str>) -> Result<usize, DataServerError> {
        match parameter {
            None => Ok(0),
            Some(name) => self
                .product_position(name)
                .ok_or_else(|| self.not_a_band(name)),
        }
    }

    /// The product named `name`, without building an error: for the
    /// per-request time lookups.
    fn product_position(&self, name: &str) -> Option<usize> {
        self.products.iter().position(|p| &*p.parameter == name)
    }

    /// The composite named `name`.
    fn composite_index(&self, name: &str) -> Option<usize> {
        self.composites.iter().position(|c| c.name == name)
    }

    /// Why `name` cannot be read as one band. A composite has no values of
    /// its own: the API layer renders its bands with `get_raster_tiles`.
    fn not_a_band(&self, name: &str) -> DataServerError {
        DataServerError::InvalidParameter(match self.composite_index(name) {
            Some(c) => format!(
                "'{name}' is an RGB composite of '{}', not a band: it has no values of its \
                 own and renders from its bands {} together",
                self.collection_id,
                self.composites[c].parameters().join(", ")
            ),
            None => format!(
                "parameter '{name}' is not served by '{}'",
                self.collection_id
            ),
        })
    }

    /// The products a multi-band request names, in its order.
    fn product_indices(&self, parameters: &[&str]) -> Result<Vec<usize>, DataServerError> {
        parameters
            .iter()
            .map(|name| self.product_index(Some(name)))
            .collect()
    }

    /// The scan `get_raster_tile` renders for a product at `time`: the
    /// latest at or before it, the first when `time` precedes every scan,
    /// the newest when `time` is `None`. The one selection both rendering
    /// and [`MapEngine::resolve_parameter_time`] use (#507).
    fn select(
        catalog: &Catalog,
        index: usize,
        time: Option<DateTime<Utc>>,
    ) -> Option<DateTime<Utc>> {
        let frames = &catalog.frames[index];
        match time {
            Some(time) => frames
                .range(..=time)
                .next_back()
                .or_else(|| frames.iter().next())
                .map(|(t, _)| *t),
            None => frames.keys().next_back().copied(),
        }
    }

    /// The scan a multi-band render of the products `indices` uses:
    /// [`Self::select`]'s rule over the scans they all have
    /// ([`select_common_time`]). The one selection `get_raster_tiles`,
    /// [`MapEngine::resolve_parameters_time`] and
    /// [`MapEngine::resolve_parameter_time`] of a composite use (#507).
    fn select_common(
        catalog: &Catalog,
        indices: &[usize],
        time: Option<DateTime<Utc>>,
    ) -> Option<DateTime<Utc>> {
        let axes: Vec<&[DateTime<Utc>]> = indices.iter().map(|&i| &*catalog.times[i]).collect();
        select_common_time(&axes, time)
    }

    /// The scans an EDR query addresses for one product: every scan for no
    /// `datetime`, else the scans inside the window, so an instant is only a
    /// scan at exactly that time (`/req/core/datetime-response` A). Never
    /// [`Self::select`]: that snapping is for renders and their cache keys.
    fn query_times(
        catalog: &Catalog,
        index: usize,
        datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
    ) -> Vec<DateTime<Utc>> {
        match datetime {
            None => catalog.frames[index].keys().copied().collect(),
            Some((start, end)) => catalog.frames[index]
                .range(start..=end)
                .map(|(time, _)| *time)
                .collect(),
        }
    }

    /// The products an EDR query names (all for `None`), each with the scans
    /// it addresses, and the query's time axis: the union of those scans. A
    /// product without a scan at one of the union's times reads null there.
    /// The names follow the shared rule (`select_parameters`, #1493):
    /// matched case-insensitively, and an unknown one is a 400 listing the
    /// products, except a composite, whose 400 says what it is.
    #[allow(clippy::type_complexity)]
    fn query_plan(
        &self,
        catalog: &Catalog,
        parameters: Option<&[String]>,
        datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
    ) -> Result<(Vec<(usize, Vec<DateTime<Utc>>)>, Vec<DateTime<Utc>>), DataServerError> {
        let mut indices: Vec<usize> = match parameters {
            None => (0..self.products.len()).collect(),
            Some(names) => {
                let products: Vec<&str> = self.products.iter().map(|p| &*p.parameter).collect();
                ds_core::edr_engine::select_parameters(Some(names), &products)
                    .map_err(|unknown| {
                        names
                            .iter()
                            .find(|n| !products.iter().any(|p| p.eq_ignore_ascii_case(n)))
                            .filter(|n| self.composite_index(n).is_some())
                            .map_or(unknown, |n| self.not_a_band(n))
                    })?
                    .into_iter()
                    .filter_map(|name| products.iter().position(|p| *p == name))
                    .collect()
            }
        };
        indices.sort_unstable();
        indices.dedup();
        let plan: Vec<(usize, Vec<DateTime<Utc>>)> = indices
            .into_iter()
            .map(|index| (index, Self::query_times(catalog, index, datetime)))
            .collect();
        let mut times: Vec<DateTime<Utc>> =
            plan.iter().flat_map(|(_, t)| t.iter().copied()).collect();
        times.sort_unstable();
        times.dedup();
        // No data, the 404 a datetime list skips.
        if times.is_empty() {
            return Err(DataServerError::LocationNotFound(
                "No scans available for the requested time range".into(),
            ));
        }
        Ok((plan, times))
    }

    /// Reject a query that would download more than [`MAX_QUERY_FETCHES`]
    /// evicted scans, before it fetches any.
    fn check_fetch_budget(
        &self,
        plan: &[(usize, Vec<DateTime<Utc>>)],
    ) -> Result<(), DataServerError> {
        let missing = plan
            .iter()
            .flat_map(|(index, own)| own.iter().map(move |time| (*index, *time)))
            .filter(|(index, time)| !FRAMES.contains_key(&self.frame_key(*index, *time)))
            .count();
        if missing > MAX_QUERY_FETCHES {
            return Err(DataServerError::QueryTooLarge(format!(
                "The query addresses {missing} scans that are not held in memory; at most \
                 {MAX_QUERY_FETCHES} per request — narrow the datetime window"
            )));
        }
        Ok(())
    }

    fn check_decode_budget(pixels: u64) -> Result<(), DataServerError> {
        if pixels > MAX_QUERY_PIXELS {
            return Err(DataServerError::QueryTooLarge(format!(
                "The query would decode {} million pixels of image blocks; at most {} million \
                 per request — narrow the datetime window, the polygon or the parameters",
                pixels.div_ceil(1_000_000),
                MAX_QUERY_PIXELS / 1_000_000
            )));
        }
        Ok(())
    }

    fn description(&self, index: usize) -> ParameterDescription {
        describe(&self.parameters[index])
    }

    /// The scan, from the cache or fetched again after eviction. A request
    /// waits for another's download of it no longer than its deadline
    /// (#1399): `DeadlineExceeded` then, and that download lands for the
    /// requests after it. Past the deadline it starts none of its own. A
    /// download reserves the scan's read from [`read_budget::BUDGET`] until
    /// it is decoded, and is `ResourceExhausted`, a 503, when it does not
    /// fit (#1614).
    fn frame(
        &self,
        index: usize,
        time: DateTime<Utc>,
        scan: &Held,
    ) -> Result<Arc<Frame>, DataServerError> {
        FRAMES.get_or_insert_with_until(
            &self.frame_key(index, time),
            ds_core::deadline::current(),
            || {
                let _permit = read_budget::BUDGET.reserve(scan.read_bytes)?;
                self.open(index, &scan.paths, source::Reader::Request)
                    .map(Arc::new)
            },
            || DataServerError::DeadlineExceeded,
        )
    }
}

impl ds_poll::PollLoop for SatelliteEngine {
    fn collection_id(&self) -> &str {
        &self.collection_id
    }

    fn lifecycle(&self) -> &ds_poll::Shutdown {
        &self.shutdown
    }

    fn poll_interval(&self) -> std::time::Duration {
        self.poll_interval
    }

    async fn run_poll_loop(&self) {
        self.poll_loop().await;
    }
}

/// An area's output cell size in degrees: the finest nadir pixel of
/// `products`, from each product's grid in the catalog (its first scan's),
/// never from which of them has a scan in the query's window. So every
/// instant of a `datetime` list, each queried alone, gets the same grid and
/// the instants join along `t`, even where only a coarser product has a
/// scan at one of them (#1436). Infinite, one cell, when no product has a
/// grid yet.
fn area_resolution(grids: &[Option<NativeGrid>], products: impl Iterator<Item = usize>) -> f64 {
    products
        .filter_map(|index| grids.get(index)?.as_ref())
        .map(|grid| grid.spacing()[0] / 111_320.0)
        .fold(f64::INFINITY, f64::min)
}

impl Catalog {
    /// `composite_bands`: per composite, the product indices of its bands.
    fn build(
        frames: Vec<BTreeMap<DateTime<Utc>, Held>>,
        parameters: &[ParameterInfo],
        extents: Vec<Option<[f64; 4]>>,
        grids: Vec<Option<NativeGrid>>,
        native_crs: &str,
        composite_bands: &[Vec<usize>],
    ) -> Catalog {
        // A grid size is advertised only when every product with a scan
        // shares it: a 0.5 km band next to 2 km products has no one grid.
        let mut sizes = grids.iter().flatten().map(NativeGrid::size);
        let grid_size = sizes
            .next()
            .filter(|first| sizes.all(|size| size == *first));
        // The native grid is the default parameter's (the first product's):
        // the layer a map shows by default. A finer band may sit on its own.
        let native_grid = grids.first().cloned().flatten();
        let spatial_extent = union_extent(extents.iter().flatten());
        let times: Vec<Arc<[DateTime<Utc>]>> = frames
            .iter()
            .map(|f| f.keys().copied().collect::<Vec<_>>().into())
            .collect();
        let mut union: Vec<DateTime<Utc>> = times.iter().flat_map(|t| t.iter().copied()).collect();
        union.sort_unstable();
        union.dedup();
        let composite_times = composite_bands
            .iter()
            .map(|bands| shared_times(&times, bands))
            .collect();
        let window_bytes = frames
            .iter()
            .flat_map(BTreeMap::values)
            .map(|h| h.weight)
            .sum();
        let info = RasterInfo {
            native_crs: native_crs.to_string(),
            spatial_extent,
            times: union,
            parameter: parameters[0].name.clone(),
            unit: parameters[0].unit.clone(),
            parameters: parameters.to_vec(),
            vertical: None,
            grid_size,
            layer_subtitle: None,
            reference_times: Vec::new(),
            native_grid,
        };
        Catalog {
            frames,
            window_bytes,
            times,
            composite_times,
            extents,
            grids,
            info: Arc::new(info),
            polled_at: None,
        }
    }
}

/// The scans every product in `bands` has, ascending: a composite's time
/// axis, the scans [`SatelliteEngine::select_common`] can pick for it.
fn shared_times(times: &[Arc<[DateTime<Utc>]>], bands: &[usize]) -> Arc<[DateTime<Utc>]> {
    let Some(&shortest) = bands.iter().min_by_key(|&&band| times[band].len()) else {
        return Arc::from([]);
    };
    times[shortest]
        .iter()
        .filter(|time| {
            bands
                .iter()
                .all(|&band| times[band].binary_search(time).is_ok())
        })
        .copied()
        .collect()
}

/// The CRS84 box covering every product's extent, seam-aware
/// ([`ds_core::geo::crs84_union`]): disks crossing the antimeridian
/// (GOES-West) union to a `west > east` box, not a −180…180 one.
fn union_extent<'a>(extents: impl Iterator<Item = &'a [f64; 4]>) -> Option<[f64; 4]> {
    ds_core::geo::crs84_union(extents.copied())
}

/// Reads full-resolution pixels of one scan through the block cache,
/// remembering the blocks already fetched for this request.
struct PixelReader<'a> {
    key: FrameKey,
    frame: &'a Frame,
    blocks: Vec<Option<Arc<[u16]>>>,
}

impl<'a> PixelReader<'a> {
    fn new(key: FrameKey, frame: &'a Frame) -> Self {
        PixelReader {
            key,
            frame,
            blocks: vec![None; frame.block_count() as usize],
        }
    }

    /// The stored integer of pixel `(row, col)`.
    fn raw(&mut self, row: u32, col: u32) -> Result<u16, DataServerError> {
        let frame = self.frame;
        let (index, offset) = frame.locate(row, col);
        let block = match &mut self.blocks[index as usize] {
            Some(block) => block,
            slot => slot.insert(STRIPS.get_or_insert_with(
                &BlockKey {
                    frame: self.key.clone(),
                    block: index,
                },
                || frame.read_block(index).map_err(DataServerError::Engine),
            )?),
        };
        Ok(block[offset])
    }

    /// The physical value of pixel `(row, col)`.
    fn value(&mut self, row: u32, col: u32) -> Result<Option<f64>, DataServerError> {
        Ok(self.frame.packing.decode(self.raw(row, col)?))
    }
}

/// EDR over the scans: a position is a time series of the pixel under the
/// point, an area a CRS84 grid sampled at the nadir resolution. Queries run
/// on async request workers; a scan the cache evicted is fetched through
/// `Source::fetch`, which is safe there.
impl EdrEngine for SatelliteEngine {
    /// Area and radius answers are fitted to the value budget (#1436).
    fn coarsens_areas(&self) -> bool {
        true
    }

    fn get_locations(&self) -> Result<Arc<LocationSnapshot>, DataServerError> {
        Ok(LocationSnapshot::empty())
    }

    fn query_location(
        &self,
        location_id: &str,
        _datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
        _parameters: Option<&[String]>,
        _z: Option<&[f64]>,
        _reference_time: Option<DateTime<Utc>>,
    ) -> Result<CoverageResponse, DataServerError> {
        Err(DataServerError::LocationNotFound(format!(
            "'{}' has no named locations (requested '{location_id}')",
            self.collection_id
        )))
    }

    fn get_parameters(&self) -> Vec<String> {
        self.parameters.iter().map(|p| p.name.clone()).collect()
    }

    fn get_parameter_descriptions(&self) -> Arc<ParameterDescriptions> {
        Arc::clone(&self.descriptions)
    }

    fn get_temporal_extent(&self) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
        let info = self.catalog.load().info.clone();
        Some((*info.times.first()?, *info.times.last()?))
    }

    fn get_available_times(&self) -> Option<Vec<DateTime<Utc>>> {
        Some(self.catalog.load().info.times.clone())
    }

    fn get_parameter_available_times(&self, parameter: &str) -> Option<Vec<DateTime<Utc>>> {
        let index = self.product_index(Some(parameter)).ok()?;
        Some(self.catalog.load().times[index].to_vec())
    }

    fn get_spatial_extent(&self) -> Option<[f64; 4]> {
        self.catalog.load().info.spatial_extent
    }

    fn supported_query_types(&self) -> Vec<String> {
        vec!["position".into(), "area".into(), "radius".into()]
    }

    fn query_position(
        &self,
        coords: &str,
        datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
        parameters: Option<&[String]>,
        _z: Option<&[f64]>,
        _reference_time: Option<DateTime<Utc>>,
    ) -> Result<CoverageResponse, DataServerError> {
        ds_core::deadline::check()?;
        let (lat, lon) = parse_point_coords(coords)?;
        let catalog = self.catalog.load();
        let (plan, times) = self.query_plan(&catalog, parameters, datetime)?;
        self.check_fetch_budget(&plan)?;
        // One block per scan, of each product's own block size.
        let mut pixels = 0u64;
        for (index, own) in &plan {
            let Some(&first) = own.first() else {
                continue;
            };
            let probe = self.frame(*index, first, &catalog.frames[*index][&first])?;
            pixels = pixels.saturating_add(probe.block_pixels().saturating_mul(own.len() as u64));
        }
        Self::check_decode_budget(pixels)?;
        let mut on_disk = false;
        let mut descriptions = HashMap::new();
        let mut ranges = HashMap::new();
        for (index, own) in plan {
            let mut values = vec![None; times.len()];
            for time in own {
                ds_core::deadline::check()?;
                let frame = self.frame(index, time, &catalog.frames[index][&time])?;
                let (c, r) = frame.gt.world_to_pixel_f64(lon, lat);
                let Some((col, row)) = frame.pixel(false, c, r) else {
                    continue;
                };
                on_disk = true;
                let slot = times.binary_search(&time).expect("time is in the union");
                values[slot] =
                    PixelReader::new(self.frame_key(index, time), &frame).value(row, col)?;
            }
            let name = self.parameters[index].name.clone();
            descriptions.insert(name.clone(), self.description(index));
            ranges.insert(
                name,
                NdArray {
                    shape: vec![times.len()],
                    axis_names: vec!["t".into()],
                    values,
                    precision: ValuePrecision::F64,
                },
            );
        }
        if !on_disk {
            return Err(DataServerError::LocationNotFound(format!(
                "POINT({lon} {lat}) is outside the imagery '{}' covers",
                self.collection_id
            )));
        }
        Ok(CoverageResponse::Single(QueryResult {
            domain: DomainDescription::PointSeries {
                x: lon,
                y: lat,
                t: times,
                z: None,
            },
            parameters: descriptions,
            ranges,
        }))
    }

    fn query_area(
        &self,
        coords: &str,
        datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
        parameters: Option<&[String]>,
        _z: Option<&[f64]>,
        _reference_time: Option<DateTime<Utc>>,
    ) -> Result<CoverageResponse, DataServerError> {
        ds_core::deadline::check()?;
        let polygon = parse_area_coords(coords)?;
        let catalog = self.catalog.load();
        let (plan, times) = self.query_plan(&catalog, parameters, datetime)?;
        let extent = catalog.info.spatial_extent;
        if !extent.is_some_and(|extent| polygon.bbox.intersects_bbox(&extent)) {
            return Err(ds_core::footprint::outside("polygon"));
        }

        self.check_fetch_budget(&plan)?;
        // Each product has its own grid (ABI bands are 0.5, 1 or 2 km): the
        // decode budget sums the block pixels its polygon's bbox covers on
        // each grid, and the output grid samples at the finest nadir pixel
        // size of the products asked for, whether or not each has a scan
        // in the window ([`area_resolution`]).
        let b = &polygon.bbox;
        let resolution = area_resolution(&catalog.grids, plan.iter().map(|(index, _)| *index));
        let mut pixels = 0u64;
        let mut probes = Vec::with_capacity(plan.len());
        for (index, own) in &plan {
            let Some(&first) = own.first() else {
                continue;
            };
            let probe = self.frame(*index, first, &catalog.frames[*index][&first])?;
            let blocks: u64 = probe
                .windows([b.west, b.south, b.east, b.north])
                .iter()
                .map(|&[c0, r0, c1, r1]| probe.blocks_in(c0, r0, c1, r1) as u64)
                .sum();
            let per_scan = blocks.saturating_mul(probe.block_pixels());
            pixels = pixels.saturating_add(per_scan.saturating_mul(own.len() as u64));
            probes.push(probe);
        }
        // The imagery's area is the disk (or the mosaic), not the bbox
        // around it (#809).
        ds_core::footprint::require_polygon(&polygon, extent, std::iter::empty(), |lon, lat| {
            probes.iter().any(|frame| {
                let (c, r) = frame.gt.world_to_pixel_f64(lon, lat);
                frame.pixel(false, c, r).is_some()
            })
        })?;
        drop(probes);
        Self::check_decode_budget(pixels)?;
        // Native resolution while the answer fits the budget, evenly
        // coarser past it (#1436). Only the output grid grows: the blocks
        // decoded are the bbox's whatever its cell size.
        let axes = polygon.fit_grid(resolution, resolution, times.len(), plan.len())?;
        let (nx, ny) = axes.dims();
        let mask = polygon.cell_mask(&axes);

        let span = if b.crosses_antimeridian() {
            b.east + 360.0 - b.west
        } else {
            b.east - b.west
        };
        let mut descriptions = HashMap::new();
        let mut ranges = HashMap::new();
        for (index, own) in plan {
            let mut values = vec![None; times.len() * ny * nx];
            for time in own {
                ds_core::deadline::check()?;
                let frame = self.frame(index, time, &catalog.frames[index][&time])?;
                let gt = &frame.gt;
                // Output cells → source pixels on a coarse grid (the
                // geostationary forward transform is the expensive step).
                let grid = ProjectionGrid::build_2d_periodic(
                    nx as u32,
                    ny as u32,
                    gt.width,
                    gt.height,
                    frame.period(false),
                    |fx, fy| (b.west + fx * span, b.north - fy * (b.north - b.south)),
                    |lon, lat| gt.world_to_pixel_f64(lon, lat),
                );
                let mut reader = PixelReader::new(self.frame_key(index, time), &frame);
                let offset = times.binary_search(&time).expect("time is in the union") * ny * nx;
                for iy in 0..ny {
                    ds_core::deadline::check()?;
                    for ix in 0..nx {
                        let cell = axes.index(ix, iy);
                        if !mask[cell] {
                            continue;
                        }
                        let (c, r) = grid.sample(ix as u32, iy as u32);
                        if let Some((col, row)) = frame.pixel(false, c, r) {
                            values[offset + cell] = reader.value(row, col)?;
                        }
                    }
                }
            }
            let name = self.parameters[index].name.clone();
            descriptions.insert(name.clone(), self.description(index));
            // The union of the scans is always a `t` axis, one scan
            // included (#1412).
            ranges.insert(
                name,
                NdArray {
                    shape: vec![times.len(), ny, nx],
                    axis_names: vec!["t".into(), "y".into(), "x".into()],
                    values,
                    precision: ValuePrecision::F64,
                },
            );
        }
        Ok(CoverageResponse::Single(QueryResult {
            domain: DomainDescription::Grid {
                x: axes.x,
                y: axes.y,
                t: Some(times),
                z: None,
                coarsened: axes.coarsened,
            },
            parameters: descriptions,
            ranges,
        }))
    }
}

impl MapEngine for SatelliteEngine {
    fn get_raster_tile(
        &self,
        bbox: [f64; 4],
        width: u32,
        height: u32,
        time: Option<DateTime<Utc>>,
        output_crs: &OutputCrs,
        parameter: Option<&str>,
        _z: Option<f64>,
        _reference_time: Option<DateTime<Utc>>,
    ) -> Result<RasterTile, DataServerError> {
        self.render(bbox, width, height, time, output_crs, parameter)
    }

    /// Every band from one scan, sharing the coordinate map between bands
    /// on the same grid (`render.rs`).
    fn get_raster_tiles(
        &self,
        bbox: [f64; 4],
        width: u32,
        height: u32,
        time: Option<DateTime<Utc>>,
        output_crs: &OutputCrs,
        parameters: &[&str],
        _z: Option<f64>,
        _reference_time: Option<DateTime<Utc>>,
    ) -> Result<Vec<RasterTile>, DataServerError> {
        self.render_bands(bbox, width, height, time, output_crs, parameters)
    }

    fn raster_info(&self) -> RasterInfo {
        (*self.catalog.load().info).clone()
    }

    fn raster_info_shared(&self) -> Arc<RasterInfo> {
        self.catalog.load().info.clone()
    }

    fn resolve_time(
        &self,
        time: Option<DateTime<Utc>>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Option<DateTime<Utc>> {
        self.resolve_parameter_time(None, time, reference_time)
    }

    /// A product's scans, or a composite's: the scans every band has, from
    /// the snapshot.
    fn parameter_times(&self, parameter: &str) -> Option<Arc<[DateTime<Utc>]>> {
        let catalog = self.catalog.load();
        match self.product_position(parameter) {
            Some(index) => Some(catalog.times[index].clone()),
            None => self
                .composite_index(parameter)
                .map(|c| catalog.composite_times[c].clone()),
        }
    }

    /// A composite resolves as `resolve_parameters_time` over its bands
    /// does, through the same `select_common`.
    fn resolve_parameter_time(
        &self,
        parameter: Option<&str>,
        time: Option<DateTime<Utc>>,
        _reference_time: Option<DateTime<Utc>>,
    ) -> Option<DateTime<Utc>> {
        let catalog = self.catalog.load();
        if let Some(c) = parameter.and_then(|name| self.composite_index(name)) {
            return Self::select_common(&catalog, &self.composite_bands[c], time);
        }
        match parameter.map_or(Some(0), |name| self.product_position(name)) {
            // `None` before the product's first scan, as `render` then
            // renders an empty tile rather than failing. Keying that on the
            // requested time would serve it blank from the meta-tile cache
            // once the scan lands (a reload's backfill, 2026-09-30).
            Some(index) => Self::select(&catalog, index, time),
            // An unknown parameter fails the render, which caches nothing.
            None => time,
        }
    }

    fn resolve_parameters_time(
        &self,
        parameters: &[&str],
        time: Option<DateTime<Utc>>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Option<DateTime<Utc>> {
        if parameters.is_empty() {
            return self.resolve_parameter_time(None, time, reference_time);
        }
        let Ok(indices) = self.product_indices(parameters) else {
            return time;
        };
        Self::select_common(&self.catalog.load(), &indices, time)
    }

    fn composites(&self) -> Arc<[CompositeDef]> {
        self.composites.clone()
    }
}

/// A dropped engine gives back everything it holds in memory. A reload drops
/// the engine it rebuilt or removed, or a rejected candidate, once the last
/// request on it ends; a reload that keeps a collection's engine drops
/// nothing. Its keys carry its own [`FrameKey::engine`], so a rebuilt engine
/// of the same collection keeps its scans.
impl Drop for SatelliteEngine {
    fn drop(&mut self) {
        cache::release(self.engine);
    }
}

impl std::fmt::Debug for SatelliteEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SatelliteEngine")
            .field("collection_id", &self.collection_id)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        cache, union_extent, BlockKey, Catalog, FrameKey, FrameWindow, PixelReader, TimeWindow,
        FRAMES, STRIPS,
    };
    use ds_core::config::{SatelliteConfig, SatelliteProductConfig};
    use ds_core::edr_engine::EdrEngine;
    use ds_core::map_engine::{MapEngine, OutputCrs, ParameterInfo};
    use ds_core::native_grid::NativeGrid;
    use std::collections::BTreeMap;
    use std::path::Path;

    /// Every GK2A band the config admits has a calibrated channel.
    #[test]
    fn gk2a_bands_are_calibrated_channels() {
        for band in ds_core::config::GK2A_BANDS {
            assert!(super::ami::channel(band).is_some(), "band {band}");
        }
        assert_eq!(
            super::ami::CHANNELS.len(),
            ds_core::config::GK2A_BANDS.len()
        );
    }

    #[test]
    fn tiled_scans_wait_for_their_tiles() {
        let at = |s: &str| s.parse::<chrono::DateTime<chrono::Utc>>().unwrap();
        let (scan, now) = (at("2026-09-27T19:20:00Z"), at("2026-09-27T19:28:00Z"));
        let ready = |tiles, expected, newest, now| {
            super::tiled_scan_ready(scan, tiles, expected, newest, now)
        };
        // Still arriving: fewer tiles than before, nothing newer, recent.
        assert!(!ready(80, Some(88), Some(scan), now));
        assert!(!ready(88, None, Some(scan), now));
        // Complete, superseded, or settled.
        assert!(ready(88, Some(88), Some(scan), now));
        assert!(ready(80, Some(88), Some(at("2026-09-27T19:30:00Z")), now));
        assert!(ready(80, Some(88), Some(scan), at("2026-09-27T19:35:00Z")));
    }

    #[test]
    fn decode_budget_caps_decode_work() {
        use super::{SatelliteEngine, MAX_QUERY_PIXELS};
        // 1024 GOES-R 2 km strips; 70 GK2A 2 km chunks, not 71.
        assert!(SatelliteEngine::check_decode_budget(1024 * 24 * 5424).is_ok());
        assert!(SatelliteEngine::check_decode_budget(70 * 1375 * 1375).is_ok());
        assert!(SatelliteEngine::check_decode_budget(71 * 1375 * 1375).is_err());
        assert!(matches!(
            SatelliteEngine::check_decode_budget(MAX_QUERY_PIXELS + 1),
            Err(ds_core::error::DataServerError::QueryTooLarge(_))
        ));
    }

    /// #1436: an area's cell size is the finest nadir pixel of every product
    /// asked for, from the catalog's grids, so it is the same whichever of
    /// them has a scan at a `datetime` list's instant; a product not asked
    /// for, or without a grid yet, does not count.
    #[test]
    fn area_resolution_is_the_finest_requested_product_grid() {
        let grid = |metres: f64| {
            NativeGrid::new(
                ds_core::geo::Crs::WebMercator,
                None,
                [100, 100],
                [0.0, 0.0],
                [metres, metres],
            )
        };
        let grids = vec![grid(2000.0), grid(500.0), None, grid(10_000.0)];
        let resolution =
            |products: &[usize]| super::area_resolution(&grids, products.iter().copied());
        assert_eq!(resolution(&[0, 1, 3]), 500.0 / 111_320.0);
        assert_eq!(resolution(&[0, 3]), 2000.0 / 111_320.0);
        assert_eq!(resolution(&[3]), 10_000.0 / 111_320.0);
        assert_eq!(resolution(&[2, 3]), 10_000.0 / 111_320.0, "no grid yet");
        assert_eq!(resolution(&[2]), f64::INFINITY);
        assert_eq!(resolution(&[7]), f64::INFINITY, "out of range");
    }

    /// A grid size is advertised only when the products share it; the
    /// native grid is the first product's, the default parameter's (#1237).
    #[test]
    fn grid_size_only_when_products_agree() {
        let parameter = |name: &str| ParameterInfo {
            name: name.into(),
            title: name.into(),
            unit: "K".into(),
        };
        let parameters = [parameter("ir"), parameter("vis")];
        let build = |sizes: Vec<Option<[u32; 2]>>| {
            let grids = sizes
                .into_iter()
                .map(|size| {
                    size.and_then(|size| {
                        NativeGrid::new(
                            ds_core::geo::Crs::WebMercator,
                            None,
                            size,
                            [0.0, 0.0],
                            [2000.0, 2000.0],
                        )
                    })
                })
                .collect();
            let info = Catalog::build(
                vec![BTreeMap::new(); 2],
                &parameters,
                vec![None; 2],
                grids,
                "geos",
                &[],
            )
            .info;
            (
                info.grid_size,
                info.native_grid.as_ref().map(NativeGrid::size),
            )
        };
        let full = Some([5424, 5424]);
        assert_eq!(build(vec![full, None]), (full, full));
        assert_eq!(build(vec![full, full]), (full, full));
        // Bands on different grids: no one grid size, the default's grid.
        assert_eq!(build(vec![full, Some([21696, 21696])]), (None, full));
        assert_eq!(build(vec![None, full]), (full, None));
        assert_eq!(build(vec![None, None]), (None, None));
    }

    #[test]
    fn union_extent_is_seam_aware() {
        let a = [150.0, -10.0, 170.0, 10.0];
        let b = [175.0, -20.0, -160.0, 5.0]; // crosses the antimeridian
        assert_eq!(
            union_extent([a, b].iter()),
            Some([150.0, -20.0, -160.0, 10.0])
        );
        assert_eq!(
            union_extent([[-10.0, 0.0, 10.0, 5.0], [20.0, 1.0, 30.0, 6.0]].iter()),
            Some([-10.0, 0.0, 30.0, 6.0])
        );
        assert_eq!(union_extent(std::iter::empty()), None);
    }

    fn at(s: &str) -> chrono::DateTime<chrono::Utc> {
        s.parse().unwrap()
    }

    const C13: &str =
        "OR_ABI-L2-CMIPF-M6C13_G19_s20262681900199_e20262681909519_c20262681909592.nc";

    /// A directory of GOES-19 band 13 scans on 2026-09-25, one per `HHMM`.
    fn c13_scans(slots: &[&str]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../testdata/goes19-abi")
            .join(C13);
        for slot in slots {
            let name = C13.replace("_s20262681900199_", &format!("_s2026268{slot}199_"));
            std::fs::copy(&fixture, dir.path().join(name)).unwrap();
        }
        dir
    }

    fn ir_engine(id: &str, dir: &Path) -> super::SatelliteEngine {
        let config = SatelliteConfig {
            provider: "goes-r".into(),
            data_path: Some(dir.to_string_lossy().into_owned().into()),
            endpoint: None,
            bucket: None,
            time_window: None,
            poll_interval_secs: 60,
            composites: Vec::new(),
            products: vec![SatelliteProductConfig {
                parameter: "ir".into(),
                title: "ir".into(),
                unit: "K".into(),
                product: "ABI-L2-CMIPF".into(),
                band: Some(13),
                variable: "CMI".into(),
            }],
        };
        super::SatelliteEngine::new(id, &config).unwrap()
    }

    /// A window starting at `start`, as `now` sees it.
    fn window_since(start: &str) -> TimeWindow {
        let since = chrono::Utc::now() - at(start);
        TimeWindow::parse(&format!("-PT{}S", since.num_seconds())).unwrap()
    }

    /// A scan that leaves the time window leaves memory with its decoded
    /// blocks, and the scans still in the window stay.
    #[test]
    fn a_scan_leaving_the_window_leaves_memory() {
        let dir = c13_scans(&["1900", "1910"]);
        let mut engine = ir_engine("sat-window-leave", dir.path());
        engine.poll_once();
        let (t0, t1) = (at("2026-09-25T19:00:00Z"), at("2026-09-25T19:10:00Z"));
        let (k0, k1) = (engine.frame_key(0, t0), engine.frame_key(0, t1));
        let frame = FRAMES.get_untracked(&k0).expect("ingested");
        let weight = frame.weight;
        assert!(FRAMES.contains_key(&k1));
        let both = FrameWindow {
            bytes: 2 * weight,
            resident_bytes: 2 * weight,
        };
        assert_eq!(engine.frame_window(), both);
        // A render decoded one of its blocks.
        PixelReader::new(k0.clone(), &frame).raw(0, 0).unwrap();
        drop(frame);
        let block = BlockKey {
            frame: k0.clone(),
            block: 0,
        };
        assert!(STRIPS.contains_key(&block));

        // Time moves on: the window now starts between the two scans.
        engine.window = Some(window_since("2026-09-25T19:05:00Z"));
        engine.poll_once();
        assert!(
            !FRAMES.contains_key(&k0),
            "out of the window, out of memory"
        );
        assert!(!STRIPS.contains_key(&block), "its decoded blocks go too");
        assert!(FRAMES.contains_key(&k1));
        let one = FrameWindow {
            bytes: weight,
            resident_bytes: weight,
        };
        assert_eq!(engine.frame_window(), one);
    }

    /// A reload that rebuilds a collection builds a second engine with the
    /// same id, and so does a rejected reload. Dropping that engine leaves
    /// the live one's scans in memory; dropping the live one frees them.
    #[test]
    fn dropping_another_engine_of_the_collection_keeps_the_live_scans() {
        let dir = c13_scans(&["1900", "1910"]);
        let live = ir_engine("sat-rebuilt", dir.path());
        live.poll_once();
        let keys: Vec<FrameKey> = ["2026-09-25T19:00:00Z", "2026-09-25T19:10:00Z"]
            .into_iter()
            .map(|t| live.frame_key(0, at(t)))
            .collect();
        let other = ir_engine("sat-rebuilt", dir.path());
        other.poll_once();
        drop(other);
        assert!(keys.iter().all(|key| FRAMES.contains_key(key)));
        let window = live.frame_window();
        assert!(window.bytes > 0);
        assert_eq!(window.resident_bytes, window.bytes);
        assert!(cache::windows().iter().any(|(c, _)| &**c == "sat-rebuilt"));

        drop(live);
        assert!(keys.iter().all(|key| !FRAMES.contains_key(key)));
        assert!(cache::windows().iter().all(|(c, _)| &**c != "sat-rebuilt"));
    }

    /// An in-window scan the cache evicted is downloaded again by the next
    /// poll, so a request reads it from memory: here the source is gone by
    /// then, and requests still answer. Evicted with no poll since, the
    /// same request has to download it, and fails.
    #[test]
    fn the_poll_downloads_an_evicted_scan_again_before_a_request_needs_it() {
        let dir = c13_scans(&["1900", "1910"]);
        let engine = ir_engine("sat-reingest", dir.path());
        engine.poll_once();
        let t0 = at("2026-09-25T19:00:00Z");
        let k0 = engine.frame_key(0, t0);
        let reingests = cache::frame_reingests();
        FRAMES.remove(&k0).expect("ingested"); // as an eviction would
        let window = engine.frame_window();
        assert!(window.resident_bytes < window.bytes);

        engine.poll_once();
        assert!(FRAMES.contains_key(&k0));
        assert_eq!(engine.frame_window().resident_bytes, window.bytes);
        assert!(cache::frame_reingests() > reingests);

        for entry in std::fs::read_dir(dir.path()).unwrap() {
            std::fs::remove_file(entry.unwrap().path()).unwrap();
        }
        let extent = engine.raster_info().spatial_extent.unwrap();
        let [w, s, e, n] = extent;
        let point = format!("POINT({} {})", (w + e) / 2.0, (s + n) / 2.0);
        let instant = Some((t0, t0));
        engine
            .query_position(&point, instant, None, None, None)
            .expect("EDR reads the scan from memory");
        let tile = engine
            .get_raster_tile(
                extent,
                16,
                16,
                Some(t0),
                &OutputCrs::Wgs84,
                None,
                None,
                None,
            )
            .expect("the render reads the scan from memory");
        assert!((0..tile.values.len()).any(|i| tile.values.value_at(i).is_some()));

        FRAMES.remove(&k0).expect("still held");
        assert!(engine
            .query_position(&point, instant, None, None, None)
            .is_err());
    }

    /// A render waiting for another request's download of an evicted scan
    /// waits no longer than its deadline (#1399), and the download still
    /// lands for the next request. Without a deadline the render waits for
    /// that download and draws it.
    #[test]
    fn a_render_waits_for_another_download_no_longer_than_its_deadline() {
        use ds_core::error::DataServerError;
        use std::sync::{mpsc, Arc};
        use std::time::{Duration, Instant};
        let dir = c13_scans(&["1900"]);
        let engine = ir_engine("sat-join-deadline", dir.path());
        engine.poll_once();
        let t0 = at("2026-09-25T19:00:00Z");
        let key = engine.frame_key(0, t0);
        let extent = engine.raster_info().spatial_extent.unwrap();
        let render = |deadline: Option<Instant>| {
            let _deadline = ds_core::deadline::enter(deadline);
            engine.get_raster_tile(
                extent,
                16,
                16,
                Some(t0),
                &OutputCrs::Wgs84,
                None,
                None,
                None,
            )
        };
        // Evicted, and the source gone: what a render draws, another
        // request's download filled.
        let frame = FRAMES.remove(&key).expect("ingested");
        for entry in std::fs::read_dir(dir.path()).unwrap() {
            std::fs::remove_file(entry.unwrap().path()).unwrap();
        }
        // Another request's download of the scan, held until released.
        let download = |release: mpsc::Receiver<()>, started: mpsc::Sender<()>| {
            FRAMES.get_or_insert_with(&key, || {
                started.send(()).unwrap();
                release.recv().unwrap();
                Ok::<_, DataServerError>(frame.clone())
            })
        };

        std::thread::scope(|scope| {
            let (release_tx, release_rx) = mpsc::channel();
            let (started_tx, started_rx) = mpsc::channel();
            let filler = scope.spawn(|| download(release_rx, started_tx));
            started_rx.recv().unwrap();
            let (done_tx, done_rx) = mpsc::channel();
            scope.spawn(move || {
                let start = Instant::now();
                let tile = render(Some(start + Duration::from_millis(200)));
                done_tx.send((tile, start.elapsed())).unwrap();
            });
            let waited = done_rx.recv_timeout(Duration::from_secs(3));
            release_tx.send(()).unwrap();
            let (tile, elapsed) = waited.expect("the render waited past its deadline");
            assert!(
                matches!(tile, Err(DataServerError::DeadlineExceeded)),
                "{:?}",
                tile.err()
            );
            assert!(elapsed >= Duration::from_millis(200), "{elapsed:?}");
            assert!(filler.join().unwrap().is_ok());
        });
        assert!(Arc::ptr_eq(&FRAMES.get_untracked(&key).unwrap(), &frame));
        render(None).expect("the next render draws the downloaded scan");

        FRAMES.remove(&key).expect("held");
        std::thread::scope(|scope| {
            let (release_tx, release_rx) = mpsc::channel();
            let (started_tx, started_rx) = mpsc::channel();
            let filler = scope.spawn(|| download(release_rx, started_tx));
            started_rx.recv().unwrap();
            let (done_tx, done_rx) = mpsc::channel();
            scope.spawn(move || done_tx.send(render(None)).unwrap());
            assert!(
                done_rx.recv_timeout(Duration::from_millis(300)).is_err(),
                "without a deadline the render waits for the download"
            );
            release_tx.send(()).unwrap();
            let tile = done_rx.recv().unwrap().expect("drawn from the download");
            assert!((0..tile.values.len()).any(|i| tile.values.value_at(i).is_some()));
            assert!(filler.join().unwrap().is_ok());
        });
    }

    #[test]
    fn shared_times_intersect_the_band_axes() {
        let axis =
            |times: &[&str]| -> std::sync::Arc<[_]> { times.iter().map(|t| at(t)).collect() };
        let times = [
            axis(&["2026-09-25T19:00:00Z", "2026-09-25T19:10:00Z"]),
            axis(&[
                "2026-09-25T19:00:00Z",
                "2026-09-25T19:10:00Z",
                "2026-09-25T19:20:00Z",
            ]),
            axis(&["2026-09-25T19:10:00Z", "2026-09-25T19:20:00Z"]),
            axis(&[]),
        ];
        let shared = |bands: &[usize]| super::shared_times(&times, bands).to_vec();
        assert_eq!(
            shared(&[0, 1]),
            [at("2026-09-25T19:00:00Z"), at("2026-09-25T19:10:00Z")]
        );
        assert_eq!(
            shared(&[1, 2, 1]),
            [at("2026-09-25T19:10:00Z"), at("2026-09-25T19:20:00Z")]
        );
        assert_eq!(shared(&[0, 1, 2]), [at("2026-09-25T19:10:00Z")]);
        assert_eq!(shared(&[2]), times[2].to_vec());
        assert!(shared(&[0, 3]).is_empty());
        assert!(shared(&[]).is_empty());
    }

    /// A composite's axis is part of the snapshot each poll swaps in: a
    /// scan leaving the time window leaves the composite too.
    #[test]
    fn composite_times_follow_eviction() {
        use ds_core::config::{
            SatelliteCompositeChannel, SatelliteCompositeConfig, SatelliteConfig,
            SatelliteProductConfig,
        };
        use ds_core::map_engine::MapEngine;
        use std::path::Path;

        const C13: &str =
            "OR_ABI-L2-CMIPF-M6C13_G19_s20262681900199_e20262681909519_c20262681909592.nc";
        const ACHT: &str =
            "OR_ABI-L2-ACHTF-M6_G19_s20262681900199_e20262681909507_c20262681912337.nc";
        let dir = tempfile::tempdir().unwrap();
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testdata/goes19-abi");
        // Both bands at 19:00 and 19:10, republished under the later stamp.
        for name in [C13, ACHT] {
            std::fs::copy(fixtures.join(name), dir.path().join(name)).unwrap();
            let later = name.replace("_s20262681900199_", "_s20262681910199_");
            std::fs::copy(fixtures.join(name), dir.path().join(later)).unwrap();
        }
        let product =
            |parameter: &str, product: &str, band, variable: &str| SatelliteProductConfig {
                parameter: parameter.into(),
                title: parameter.into(),
                unit: "K".into(),
                product: product.into(),
                band,
                variable: variable.into(),
            };
        let channel = |parameter: &str| {
            Some(SatelliteCompositeChannel {
                parameter: parameter.into(),
                minus: None,
                min: 180.0,
                max: 330.0,
                gamma: 1.0,
            })
        };
        let config = SatelliteConfig {
            provider: "goes-r".into(),
            data_path: Some(dir.path().to_string_lossy().into_owned().into()),
            endpoint: None,
            bucket: None,
            time_window: None,
            poll_interval_secs: 60,
            products: vec![
                product("ir", "ABI-L2-CMIPF", Some(13), "CMI"),
                product("cloud", "ABI-L2-ACHTF", None, "TEMP"),
            ],
            composites: vec![SatelliteCompositeConfig {
                name: "rgb".into(),
                title: None,
                recipe: None,
                red: channel("ir"),
                green: channel("cloud"),
                blue: channel("ir"),
            }],
        };
        let mut engine = super::SatelliteEngine::new("goes19-evict", &config).unwrap();
        engine.poll_once();
        let (t0, t1) = (at("2026-09-25T19:00:00Z"), at("2026-09-25T19:10:00Z"));
        assert_eq!(&*engine.parameter_times("rgb").unwrap(), [t0, t1]);
        assert_eq!(
            engine.resolve_parameter_time(Some("rgb"), None, None),
            Some(t1)
        );

        // Time moves on: the window now starts between the two scans.
        let since = chrono::Utc::now() - at("2026-09-25T19:05:00Z");
        engine.window = Some(TimeWindow::parse(&format!("-PT{}S", since.num_seconds())).unwrap());
        engine.poll_once();
        assert_eq!(&*engine.parameter_times("ir").unwrap(), [t1]);
        assert_eq!(&*engine.parameter_times("rgb").unwrap(), [t1]);
        assert_eq!(
            engine.resolve_parameter_time(Some("rgb"), Some(t0), None),
            Some(t1)
        );
    }
}
