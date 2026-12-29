//! `PostgisEngine` — implements the `ds_core::edr_engine::EdrEngine` trait on top
//! of a [`deadpool_postgres`] pool and a [`MetadataCache`].
//!
//! DB work is async; the trait is sync. The bridge is
//! `tokio::task::block_in_place(|| Handle::current().block_on(..))` on the
//! shared query runtime, where EDR, Features and GetFeatureInfo run these
//! calls. The engine never calls `block_on` from an async context without
//! first entering `block_in_place`. Every statement path goes through
//! [`Checkouts::block_on`], which ends the call's statements at the
//! request deadline and cancels them in the database (#1500).

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::stream::{StreamExt, TryStreamExt};

use arc_swap::ArcSwapOption;
use chrono::{DateTime, Utc};
use ds_core::edr_engine::EdrEngine;
use ds_core::error::DataServerError;
use ds_core::feature::{
    check_area_station_count, check_mask_budget, parse_area_coords, Feature, FeaturePage,
    FeatureQuery, Geometry, PropertyValue, QueryPolygon, MAX_AREA_POINT_COVERAGES,
};
use ds_core::feature_pick::{FeaturePick, PickedFeature, PickedFeatures};
use ds_core::model::{
    CoverageResponse, DomainDescription, Location, LocationSnapshot, NdArray, ParameterDescription,
    ParameterDescriptions, QueryResult, ValuePrecision,
};
use ds_poll::Shutdown;
use tokio_postgres::Row;

use crate::config::PostgisEngineConfig;
use crate::health::{Health, HealthSnapshot, HealthStatus, LiveHealth};
use crate::metadata::{CollectionMeta, LocationsCut, MetadataCache};
use crate::pool::DbPool;
use crate::query::{
    build_area_set, build_events_area, build_events_feature, build_events_features,
    build_events_pick, build_events_window, build_location, build_position,
    build_stations_in_polygon, events_area_allowed, first_observation_column, params_as_refs,
    BuiltQuery, EventIdMatch, EventsSelection, WindowAttrs, DEFAULT_POSITION_RADIUS_M,
    MAX_AREA_QUERIES, MAX_EVENTS_PAGE, MAX_OBSERVATION_ROWS, MAX_RESPONSE_VALUES,
    MAX_STATIONS_IN_POLYGON, SET_BASED_MAX_WINDOW,
};
use crate::schema::{EventsShape, ObservationSchema};
use crate::statement_deadline::Checkouts;
use crate::station_map::StationSymbols;

/// Time-ordered observation values for a single parameter. Exists to
/// keep the Clippy `type_complexity` lint happy without papering over
/// the intent.
type ParamSeries = Vec<(DateTime<Utc>, Option<f64>)>;

/// How an area query reads its stations' observations (#1062). Not part of
/// the engine contract: [`PostgisEngine::query_area_on`] takes it so the
/// database tests can run both paths on one dataset.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AreaPath {
    /// One statement per observation table (`long` and `wide` one,
    /// `per_parameter` one per requested parameter) for every station in the
    /// polygon at once, rows ordered by station and time and charged against
    /// [`MAX_RESPONSE_VALUES`] as they stream in. For short windows: a single
    /// instant over a whole network is one statement, not one per station.
    SetBased,
    /// One statement per station (per station and parameter for
    /// `per_parameter`), at most 16 in flight, each capped at
    /// [`MAX_OBSERVATION_ROWS`] rows and the whole fan-out at
    /// [`MAX_AREA_QUERIES`] statements. For long windows, where each
    /// station's `(station, time)` index range scan is the cheap unit.
    FanOut,
}

/// `SELECT 1` health-ping cadence — the `/health` reachability probe (#110).
const PING_INTERVAL: Duration = Duration::from_secs(30);
/// Per-ping deadline; a slower response counts as unreachable.
const PING_TIMEOUT: Duration = Duration::from_secs(2);

const SCHEMA_PENDING: u8 = 0;
const SCHEMA_VALID: u8 = 1;
const SCHEMA_INVALID: u8 = 2;

/// Collection-scoped engine. Cheap to clone (Arcs inside); axum handlers
/// hold it behind `Arc<dyn EdrEngine>` as is done for every engine.
pub struct PostgisEngine {
    collection_id: String,
    config: Arc<PostgisEngineConfig>,
    pool: Arc<DbPool>,
    cache: Arc<MetadataCache>,
    /// DB reachability and metrics counters, independent of schema validity.
    health: Health,
    schema_state: AtomicU8,
    refresh_lock: tokio::sync::Mutex<()>,
    privileges: crate::privileges::PrivilegeAudit,
    indexes: crate::indexes::IndexAudit,
    /// The `/metrics` pool label: `pool_label`, else [`crate::pool::PoolKey::label`].
    pool_key_label: String,
    /// Edge-triggered stop signal for `poll_loop` (shared lifecycle, #481);
    /// a `shutdown()` that fires before the spawned loop began (rapid-reload
    /// race) is still observed.
    shutdown: Shutdown,
    /// Process-unique id of this engine: the station-frame cache keys on it,
    /// so a rebuilt engine never reads its predecessor's frames (#1063).
    instance_id: u64,
    /// The station layers' style facts, set by the server when it wires them
    /// (#1063); `None` while no map API serves them, which also skips the
    /// per-refresh frame fingerprint.
    station_symbols: ArcSwapOption<StationSymbols>,
    /// The station layers' `content_version` (#1063): odd, so never `0`;
    /// refreshed with the metadata ([`crate::station_map::frame_version`]).
    frame_version: AtomicU64,
}

impl std::fmt::Debug for PostgisEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PostgisEngine")
            .field("collection_id", &self.collection_id)
            .field("pool_max_size", &self.pool.status().max_size)
            .field("cache_version", &self.cache.load().version)
            .finish()
    }
}

impl PostgisEngine {
    pub fn new(
        collection_id: impl Into<String>,
        config: Arc<PostgisEngineConfig>,
        pool: Arc<DbPool>,
    ) -> Self {
        let collection_id = collection_id.into();
        // Pool label for the public /metrics: explicit `pool_label`, else a
        // hash that names no user, host or database (#586).
        let pool_key_label = config.pool_label.clone().unwrap_or_else(|| {
            crate::pool::normalize_dsn(&config.dsn)
                .map(|dsn| dsn.key.label())
                .unwrap_or_else(|_| "unknown".to_string())
        });
        // Seeded with what the config alone determines, so the parameter
        // descriptions (#1072) and a property filter on a configured station
        // column (#1024) are served before the first refresh lands.
        let cache = Arc::new(MetadataCache::new(&config));
        let privileges = crate::privileges::PrivilegeAudit::new(&config, &pool);
        let indexes = crate::indexes::IndexAudit::new(&config, &pool);
        Self {
            collection_id,
            config,
            pool,
            cache,
            health: Health::new(),
            schema_state: AtomicU8::new(SCHEMA_PENDING),
            refresh_lock: tokio::sync::Mutex::new(()),
            privileges,
            indexes,
            pool_key_label,
            shutdown: Shutdown::new(),
            // Shared with every station engine's frames (#1204).
            instance_id: ds_render::station_symbols::next_frame_source(),
            station_symbols: ArcSwapOption::empty(),
            frame_version: AtomicU64::new(1),
        }
    }

    pub fn collection_id(&self) -> &str {
        &self.collection_id
    }

    pub fn pool(&self) -> &Arc<DbPool> {
        &self.pool
    }

    pub fn config(&self) -> &PostgisEngineConfig {
        &self.config
    }

    pub fn cache(&self) -> &MetadataCache {
        &self.cache
    }

    /// O(1) live health: schema validity, then reachability and inventory caps.
    /// A successful ping cannot clear a pending or invalid schema.
    pub fn live_health(&self) -> Option<LiveHealth> {
        match self.schema_state.load(Ordering::Acquire) {
            SCHEMA_INVALID => return Some(LiveHealth::SchemaInvalid),
            SCHEMA_PENDING => return Some(LiveHealth::ValidationPending),
            _ => {}
        }
        LiveHealth::from_parts(
            self.health.live_status(),
            self.locations_cut(),
            self.config.max_locations,
        )
    }

    /// Which read `max_locations` cut in the cached snapshot, if any (#1061).
    pub fn locations_cut(&self) -> Option<LocationsCut> {
        self.cache.load().locations_cut
    }

    /// Whether `max_locations` cut the cached snapshot (#1061): the
    /// `postgis_locations_truncated` gauge.
    pub fn locations_truncated(&self) -> bool {
        self.locations_cut().is_some()
    }

    /// Health + metrics-counter snapshot for the `/metrics` scrape.
    pub fn health_snapshot(&self) -> HealthSnapshot {
        self.health.snapshot()
    }

    /// The `/metrics` pool label: `pool_label`, else [`crate::pool::PoolKey::label`].
    pub fn pool_key_label(&self) -> &str {
        &self.pool_key_label
    }

    /// Hand the station layers their style facts (#1063). The server calls
    /// this on every load that wires a station collection to a map API,
    /// whether the engine was built or reused, since a reload can change the
    /// styles without changing the collection. From the next metadata
    /// refresh on, each refresh also fingerprints the frames' rows.
    pub fn set_station_symbols(&self, symbols: StationSymbols) {
        self.station_symbols.store(Some(Arc::new(symbols)));
    }

    pub(crate) fn station_symbols(&self) -> Option<Arc<StationSymbols>> {
        self.station_symbols.load_full()
    }

    pub(crate) fn instance_id(&self) -> u64 {
        self.instance_id
    }

    /// The station layers' content version (#1063): moves when a metadata
    /// refresh finds the advertised frames' rows or the station list
    /// changed. Odd, never `0`.
    pub fn frame_version(&self) -> u64 {
        self.frame_version.load(Ordering::Acquire)
    }

    /// Re-fingerprint the station frames after a successful metadata refresh
    /// (#1063). A failure keeps no stale promise: it moves the version, so
    /// the frames are read again rather than served from a fingerprint that
    /// could not be checked.
    async fn refresh_frame_version(&self) {
        if self.config.events().is_some() || self.station_symbols.load().is_none() {
            return;
        }
        let meta = self.cache.load();
        match crate::station_map::frame_version(&self.config, &self.pool, &meta).await {
            Ok(version) => self.frame_version.store(version, Ordering::Release),
            Err(e) => {
                tracing::warn!(
                    collection = %self.collection_id, error = %e,
                    "postgis: station map fingerprint failed — station frames will be read again"
                );
                let next = self.frame_version().wrapping_add(2) | 1;
                self.frame_version.store(next, Ordering::Release);
            }
        }
    }

    /// Run a one-shot metadata refresh. Used at construction and by the
    /// `/admin/collections/reload` path. Validates the schema before publishing
    /// metadata; transient failures retain the previous snapshot, while a
    /// confirmed mismatch blocks data access and degrades health.
    pub async fn refresh_metadata(&self) -> Result<(), DataServerError> {
        let start = Instant::now();
        let was_cut = self.locations_cut();
        let _refresh = self.refresh_lock.lock().await;
        let had_future = self.cache.load().future_latest.is_some();
        let result = self.refresh_metadata_checked().await;
        if result.is_ok() {
            self.refresh_frame_version().await;
        }
        // Advisory and independent of schema/metadata success. Completed audits
        // do no further I/O; unchecked audits retry without changing health.
        self.check_advisories().await;
        self.health.record_refresh(result.is_ok(), start.elapsed());
        let now_cut = self.locations_cut();
        if result.is_ok() && now_cut != was_cut {
            // Log the transitions only: `/health` and the gauge carry the
            // state while it lasts.
            match now_cut {
                Some(cut) => tracing::warn!(
                    collection = %self.collection_id,
                    max_locations = self.config.max_locations,
                    "postgis: {} (collection degraded)",
                    cut.reason(self.config.max_locations)
                ),
                None => tracing::info!(
                    collection = %self.collection_id,
                    max_locations = self.config.max_locations,
                    "postgis: station list fits max_locations again"
                ),
            }
        }
        let future = self.cache.load().future_latest;
        if result.is_ok() && future.is_some() != had_future {
            // Transitions only (#1139), like the cut above: every refresh
            // meanwhile serves the extent that ends at now.
            match future {
                Some(latest) => tracing::warn!(
                    collection = %self.collection_id,
                    %latest,
                    "postgis: observations are dated in the future: the advertised temporal \
                     extent ends at the latest observation not after now"
                ),
                None => tracing::info!(
                    collection = %self.collection_id,
                    "postgis: no observations are dated in the future any more"
                ),
            }
        }
        result
    }

    async fn check_advisories(&self) {
        tokio::join!(
            self.privileges.check(&self.collection_id, &self.pool),
            self.indexes.check(&self.collection_id, &self.pool),
        );
    }

    // These errors reach public /health at boot: diagnostics belong in logs.
    async fn refresh_metadata_checked(&self) -> Result<(), DataServerError> {
        if let Err(e) = crate::validation::validate(&self.pool, &self.config).await {
            tracing::warn!(
                collection = %self.collection_id, error = ?e,
                "postgis: schema validation failed"
            );
            if matches!(e, crate::validation::ValidationError::Mismatch(_)) {
                self.schema_state.store(SCHEMA_INVALID, Ordering::Release);
            }
            self.reject_invalid_schema()?;
            return Err(DataServerError::Engine(
                "database schema validation unavailable (see server logs)".into(),
            ));
        }
        if let Err(e) = self.cache.refresh(&self.config, &self.pool).await {
            tracing::warn!(
                collection = %self.collection_id, error = %e,
                "postgis: metadata refresh failed"
            );
            if matches!(e, crate::metadata::MetadataError::GeometryMismatch) {
                self.schema_state.store(SCHEMA_INVALID, Ordering::Release);
                return Err(DataServerError::Engine(
                    crate::validation::SCHEMA_ERROR.into(),
                ));
            }
            return Err(DataServerError::Engine(
                "metadata refresh failed (database error; see server logs)".into(),
            ));
        }
        self.schema_state.store(SCHEMA_VALID, Ordering::Release);
        Ok(())
    }

    /// Requests only consult this atomic state; database validation runs on refresh.
    ///
    /// A collection whose tables no refresh has validated yet (the database
    /// unreachable since boot, or the first refresh still running) is not
    /// ready: [`DataServerError::ResourceExhausted`], a 503 with
    /// `Retry-After: 1` in every API, logged at WARN (#1446). A confirmed
    /// mismatch stays the 500: retrying does not fix a configuration.
    pub(crate) fn require_validated(&self) -> Result<(), DataServerError> {
        match self.schema_state.load(Ordering::Acquire) {
            SCHEMA_VALID => Ok(()),
            SCHEMA_INVALID => Err(DataServerError::Engine(
                crate::validation::SCHEMA_ERROR.into(),
            )),
            _ => {
                tracing::warn!(
                    collection = %self.collection_id,
                    "postgis: {}; answering 503 until a refresh validates the tables",
                    crate::validation::PENDING_ERROR
                );
                Err(DataServerError::ResourceExhausted)
            }
        }
    }

    /// A pending engine may still expose its empty, config-seeded inventory.
    pub(crate) fn reject_invalid_schema(&self) -> Result<(), DataServerError> {
        if self.schema_state.load(Ordering::Acquire) == SCHEMA_INVALID {
            return Err(DataServerError::Engine(
                crate::validation::SCHEMA_ERROR.into(),
            ));
        }
        Ok(())
    }

    pub(crate) fn check_geometry_row(&self, row: &Row) -> Result<(), DataServerError> {
        if !crate::validation::geometry_row_valid(row) {
            self.schema_state.store(SCHEMA_INVALID, Ordering::Release);
            tracing::warn!(collection = %self.collection_id, "postgis: returned geometry is not a Point with SRID 4326");
        }
        self.reject_invalid_schema()
    }

    /// `SELECT 1` with a 2 s deadline — the `/health` reachability probe.
    ///
    /// Uses a **dedicated** connection (`DbPool::connect_apart`), NOT the shared
    /// pool: a busy pool (all connections checked out by request handlers) would
    /// otherwise make `pool.get()` time out and masquerade as DB unreachability,
    /// flipping a perfectly-healthy collection to `degraded`. The probe measures
    /// reachability only; pool saturation is observable via `postgis_pool_waiting`.
    /// It connects as the pool's connections do, TLS included, so the two cannot
    /// disagree about the server.
    async fn ping(&self) -> bool {
        let probe = async {
            let (client, conn) = self.pool.connect_apart().await.ok()?;
            // Drive the connection INLINE (no `tokio::spawn`): if the outer
            // timeout drops this future, both the query and the connection driver
            // drop with it — a detached spawned task would instead leak one
            // orphan driver per timed-out ping until its socket closed.
            tokio::pin!(conn);
            let ok = tokio::select! {
                res = client.query_one("SELECT 1", &[]) => res.is_ok(),
                // The driver future only resolves if the connection errors/closes.
                _ = &mut conn => false,
            };
            Some(ok)
        };
        matches!(
            tokio::time::timeout(PING_TIMEOUT, probe).await,
            Ok(Some(true))
        )
    }

    /// Background loop: a `SELECT 1` ping every [`PING_INTERVAL`] (the `/health`
    /// reachability probe) and a metadata
    /// refresh every `metadata_refresh_secs` (keeps the location list / extents /
    /// `locations_window` set current — a failed refresh keeps the previous
    /// snapshot, so a blip never empties the cache). Spawned on the dedicated
    /// background poll runtime (never a request worker, #221); exits on
    /// `shutdown()`. The metadata-refresh interval skips its first tick (boot
    /// already refreshed), but the ping fires immediately so `/health` is
    /// accurate within ~2 s of boot.
    pub async fn poll_loop(&self) {
        // Two cadences in one task, so this keeps its own `select!` over the
        // shared [`Shutdown`] rather than using a single `PollTicker`.
        let mut refresh_iv = tokio::time::interval(Duration::from_secs(
            self.config.metadata_refresh_secs.max(1),
        ));
        refresh_iv.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        refresh_iv.tick().await; // boot already refreshed — skip the immediate tick
        let mut ping_iv = tokio::time::interval(PING_INTERVAL); // first tick fires now
        ping_iv.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                biased;
                _ = self.shutdown.wait() => {
                    tracing::info!(collection = %self.collection_id, "postgis: poll loop shutting down");
                    break;
                }
                _ = ping_iv.tick() => {
                    // Log only on a transition (not every tick) so log-based
                    // alerting sees DB down/recovery without spam.
                    let reachable = self.ping().await;
                    match self.health.record_ping(reachable) {
                        Some(HealthStatus::Degraded) => tracing::warn!(
                            collection = %self.collection_id,
                            "postgis: DB unreachable (health ping failed) — collection degraded"
                        ),
                        Some(HealthStatus::Ready) => tracing::info!(
                            collection = %self.collection_id,
                            "postgis: DB reachable again"
                        ),
                        None => {}
                    }
                    if reachable {
                        if self.schema_state.load(Ordering::Acquire) != SCHEMA_VALID {
                            let _ = self.refresh_metadata().await;
                        } else {
                            self.check_advisories().await;
                        }
                    }
                }
                _ = refresh_iv.tick() => {
                    if let Err(e) = self.refresh_metadata().await {
                        tracing::warn!(
                            collection = %self.collection_id,
                            error = %e,
                            "postgis: background metadata refresh failed — keeping the previous snapshot"
                        );
                    }
                }
            }
        }
    }

    /// Signal [`poll_loop`] to stop (called on reload before the engine is
    /// replaced).
    pub fn shutdown(&self) {
        self.shutdown.shutdown();
    }

    fn load_meta(&self) -> Arc<CollectionMeta> {
        self.cache.load()
    }

    /// Events-shape area query: one SQL statement over the event table, one
    /// `Point` coverage per returned event row. An empty window is a valid
    /// empty `CoverageCollection` (no strikes in the area is an answer, not
    /// a 404 — unlike a missing station). The answer holds at most
    /// [`MAX_AREA_POINT_COVERAGES`] events ([`events_area_allowed`]).
    fn query_area_events(
        &self,
        shape: &EventsShape,
        coords: &str,
        datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
        parameters: Option<&[String]>,
    ) -> Result<CoverageResponse, DataServerError> {
        self.query_area_events_within(
            shape,
            coords,
            datetime,
            parameters,
            MAX_AREA_POINT_COVERAGES,
        )
    }

    /// [`Self::query_area_events`] bounded by `cap` events: the statement
    /// reads one row more, and a window that holds it is the 400, checked
    /// before any row is decoded.
    fn query_area_events_within(
        &self,
        shape: &EventsShape,
        coords: &str,
        datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
        parameters: Option<&[String]>,
        cap: usize,
    ) -> Result<CoverageResponse, DataServerError> {
        let (built, source_keys) =
            self.events_area_query(shape, coords, datetime, parameters, cap)?;
        let key_refs: Vec<&str> = source_keys.iter().map(String::as_str).collect();
        let rows = run_single_query_sync(&self.pool, built)?;
        if rows.len() > events_area_allowed(key_refs.len(), cap) {
            return Err(events_budget_exceeded(key_refs.len(), cap));
        }
        for row in &rows {
            self.check_geometry_row(row)?;
        }
        let events = decode_event_rows(&rows, &key_refs)?;
        Ok(CoverageResponse::Collection(assemble_event_coverages(
            &self.config,
            &key_refs,
            events,
        )))
    }

    /// The statement an events area query bounded by `cap` events runs,
    /// and the source keys it reads. Its `LIMIT` is one row past
    /// [`events_area_allowed`]: a window holding more events is detected as
    /// that one row, never truncated silently, and nothing past it is read.
    fn events_area_query(
        &self,
        shape: &EventsShape,
        coords: &str,
        datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
        parameters: Option<&[String]>,
        cap: usize,
    ) -> Result<(BuiltQuery, Vec<String>), DataServerError> {
        let source_keys = resolve_source_keys(&self.config, parameters)?;
        let key_refs: Vec<&str> = source_keys.iter().map(String::as_str).collect();
        let polygon_wkt = area_wkt(coords)?;

        // No `datetime` never means full history — fall back to the
        // configured window ending "now", as Features does (#503).
        let (t0, t1) = datetime.unwrap_or_else(|| self.events_default_range());

        let row_limit = events_area_allowed(key_refs.len(), cap) + 1;
        let built = build_events_area(
            shape,
            &self.config.parameters,
            &polygon_wkt,
            (t0, t1),
            &key_refs,
            row_limit,
        )
        .map_err(|e| DataServerError::Engine(format!("build_events_area: {e}")))?;
        Ok((built, source_keys))
    }

    /// The events shape, or the 400 of a station collection.
    fn events_shape(&self) -> Result<&EventsShape, DataServerError> {
        match &self.config.observations {
            ObservationSchema::Events(shape) => Ok(shape),
            _ => Err(DataServerError::InvalidParameter(
                "not an events collection".into(),
            )),
        }
    }

    /// The statement [`EdrEngine::query_area`] runs for this request on an
    /// events collection, bounded by [`MAX_AREA_POINT_COVERAGES`]. Not part
    /// of the engine contract: public so the tests can check its `LIMIT`.
    #[doc(hidden)]
    pub fn events_area_statement(
        &self,
        coords: &str,
        datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
        parameters: Option<&[String]>,
    ) -> Result<BuiltQuery, DataServerError> {
        self.events_area_statement_within(coords, datetime, parameters, MAX_AREA_POINT_COVERAGES)
    }

    /// [`Self::events_area_statement`] bounded by `cap` events instead. Not
    /// part of the engine contract, and never a request's, which is always
    /// bounded by [`MAX_AREA_POINT_COVERAGES`]: the database tests pass a
    /// small `cap`, so a window past it holds few rows.
    #[doc(hidden)]
    pub fn events_area_statement_within(
        &self,
        coords: &str,
        datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
        parameters: Option<&[String]>,
        cap: usize,
    ) -> Result<BuiltQuery, DataServerError> {
        self.events_area_query(self.events_shape()?, coords, datetime, parameters, cap)
            .map(|(built, _)| built)
    }

    /// The area query of an events collection bounded by `cap` events
    /// instead of [`MAX_AREA_POINT_COVERAGES`], as
    /// [`Self::events_area_statement_within`]: for the database tests only.
    #[doc(hidden)]
    pub fn events_area_within(
        &self,
        coords: &str,
        datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
        parameters: Option<&[String]>,
        cap: usize,
    ) -> Result<CoverageResponse, DataServerError> {
        self.require_validated()?;
        self.query_area_events_within(self.events_shape()?, coords, datetime, parameters, cap)
    }

    /// WMS GetFeatureInfo on the events layer (#1100): the events whose
    /// disc a map frame at `pick.time` draws over the picked pixel. The
    /// frame's window is the render's, `(end - window, end]` with `end` from
    /// [`crate::maps::resolve_window_end`]; no data yet is an empty answer.
    /// The pick reads the table on every request while the frame draws a
    /// cached read, so on an unsettled frame it can list a strike written
    /// late that the frame draws only from the next refresh bringing a
    /// newer strike (#1432); a settled frame and its picks agree.
    /// The place is [`crate::maps::pick_region`]: the picked pixel grown by
    /// the disc each strike is drawn as, on the map's grid, so a click
    /// anywhere on a drawn disc finds its strike. One statement
    /// ([`build_events_pick`]) on the engine's EDR bridge, `block_in_place`
    /// on the query runtime GetFeatureInfo reads on, never the map's
    /// `spawn_blocking` one. Newest first, at most `pick.limit`, every event
    /// in the region counted. Each event answers its time, its id
    /// (`id_col`), every configured parameter by name (filtered as EDR
    /// filters it), its `type` from `cloud_indicator_col` and its
    /// `peak_current_ka` from `peak_current_col` when declared and no
    /// parameter already reads that column.
    pub(crate) fn pick_events(
        &self,
        shape: &EventsShape,
        pick: &FeaturePick<'_>,
    ) -> Result<PickedFeatures, DataServerError> {
        self.require_validated()?;
        let meta = self.load_meta();
        let Some(end) =
            crate::maps::resolve_window_end(&meta, pick.time, crate::maps::EVENTS_TIME_STEP)
        else {
            return Ok(PickedFeatures::default());
        };
        // The window the frame draws (`maps::window_key`).
        let window = crate::maps::frame_window(&self.config);
        let source_keys = resolve_source_keys(&self.config, None)?;
        let key_refs: Vec<&str> = source_keys.iter().map(String::as_str).collect();
        let built = build_events_pick(
            shape,
            &self.config.parameters,
            &footprint_wkt(pick),
            (end - window, end),
            &key_refs,
            pick.limit,
        )
        .map_err(|e| DataServerError::Engine(format!("build_events_pick: {e}")))?;
        let rows = run_single_query_sync(&self.pool, built)?;
        for row in &rows {
            self.check_geometry_row(row)?;
        }
        let number_matched = match rows.first() {
            Some(row) => row
                .try_get::<_, i64>("mc_matched")
                .map_err(|e| DataServerError::Engine(format!("decode event count: {e}")))?
                .max(0) as usize,
            None => 0,
        };
        let mut features = Vec::with_capacity(rows.len());
        for row in &rows {
            // A degenerate geometry (ST_X of POINT EMPTY) has no position:
            // counted, as the database counted it, but not listed.
            if let Some(feature) =
                EventRecord::decode(&self.config, shape, &key_refs, row)?.into_picked()
            {
                features.push(feature);
            }
        }
        Ok(PickedFeatures {
            features,
            number_matched,
        })
    }

    /// Features `/items` on the events shape (#503): one feature per event
    /// of the request's `bbox` and `datetime` (without one, the
    /// `default_datetime` window ending now, as EDR reads it), newest first
    /// and ties by id, `limit` at a time. A page is one statement that
    /// starts after the cursor's `(time, id)`, a keyset predicate the time
    /// index serves, never an offset. No count runs: `number_matched` is
    /// reported only by a first page that holds every match, and is `None`
    /// on every other page.
    pub(crate) fn event_features(
        &self,
        shape: &EventsShape,
        query: &FeatureQuery,
    ) -> Result<FeaturePage, DataServerError> {
        // The API turns these down first; a caller other than the API gets
        // the same answer rather than an unfiltered page.
        if query.offset > 0 {
            return Err(DataServerError::InvalidParameter(
                "this collection pages by cursor: follow the next link; offset is not supported"
                    .into(),
            ));
        }
        if !query.sortby.is_empty() || !query.property_filters.is_empty() {
            return Err(DataServerError::InvalidParameter(
                "events have no sortable or filterable properties".into(),
            ));
        }
        let after = query
            .cursor
            .as_deref()
            .map(|cursor| {
                crate::feature::EventKey::parse(cursor).ok_or_else(|| {
                    DataServerError::InvalidParameter(
                        "cursor is not a page cursor of this collection: follow the next link"
                            .into(),
                    )
                })
            })
            .transpose()?;
        self.require_validated()?;
        let (start, end) = match &query.datetime {
            Some(datetime) => (datetime.start, datetime.end),
            None => {
                let (start, end) = self.events_default_range();
                (Some(start), Some(end))
            }
        };
        let selection = EventsSelection {
            start,
            end,
            bbox: query.bbox.map(|b| [b.west, b.south, b.east, b.north]),
            after: after.as_ref().map(|key| (key.time, key.id.as_str())),
        };
        let limit = query.limit.min(MAX_EVENTS_PAGE);
        let source_keys = resolve_source_keys(&self.config, None)?;
        let key_refs: Vec<&str> = source_keys.iter().map(String::as_str).collect();
        let page = build_events_features(
            shape,
            &self.config.parameters,
            &selection,
            &key_refs,
            limit + 1,
        )
        .map_err(|e| DataServerError::Engine(format!("build_events_features: {e}")))?;
        let rows = run_single_query_sync(&self.pool, page)?;
        for row in &rows {
            self.check_geometry_row(row)?;
        }
        let more = rows.len() > limit;
        let mut features = Vec::with_capacity(rows.len().min(limit));
        for row in rows.iter().take(limit) {
            features.push(EventRecord::decode(&self.config, shape, &key_refs, row)?.into_feature());
        }
        let next_cursor = more
            .then(|| features.last().map(|f| f.id.clone()))
            .flatten();
        let number_returned = features.len();
        // Known for free only when this page holds every match: the first
        // page, with none after it. Otherwise left out; never counted.
        let number_matched = (after.is_none() && !more).then_some(number_returned);
        Ok(FeaturePage {
            features,
            number_matched,
            number_returned,
            next_offset: None,
            next_cursor,
        })
    }

    /// Features `/items/{featureId}` on the events shape (#503): the event of
    /// the id's `(time, id)` key, a primary-key lookup
    /// ([`run_event_by_key_sync`]). An id that is no event key as this engine
    /// writes it ([`crate::feature::EventKey::parse`]), or whose id part the
    /// id column's type cannot hold, is not found, without a query.
    pub(crate) fn event_feature(
        &self,
        shape: &EventsShape,
        feature_id: &str,
    ) -> Result<Feature, DataServerError> {
        let not_found = || DataServerError::FeatureNotFound(feature_id.to_string());
        let key = crate::feature::EventKey::parse(feature_id).ok_or_else(not_found)?;
        self.require_validated()?;
        let source_keys = resolve_source_keys(&self.config, None)?;
        let key_refs: Vec<&str> = source_keys.iter().map(String::as_str).collect();
        let built = |id_match| {
            build_events_feature(
                shape,
                &self.config.parameters,
                &key_refs,
                (key.time, &key.id),
                id_match,
            )
            .map_err(|e| DataServerError::Engine(format!("build_events_feature: {e}")))
        };
        let column = built(EventIdMatch::Column)?;
        let text = built(EventIdMatch::Text)?;
        let rows = run_event_by_key_sync(&self.pool, column, text, &key.id)?;
        for row in &rows {
            self.check_geometry_row(row)?;
        }
        let row = rows.first().ok_or_else(not_found)?;
        let feature = EventRecord::decode(&self.config, shape, &key_refs, row)?.into_feature();
        // One event, one id: an id the column only compares equal to (a
        // padded `char(n)`) names no feature, as a non-canonical time does.
        if feature.id != feature_id {
            return Err(not_found());
        }
        Ok(feature)
    }

    /// The window an events query without `datetime` reads: the configured
    /// `default_datetime` ending now, both ends included. One home for EDR's
    /// area query and Features (#503), so they cannot drift.
    fn events_default_range(&self) -> (DateTime<Utc>, DateTime<Utc>) {
        self.events_default_range_at(Utc::now())
    }

    /// [`Self::events_default_range`] ending at `now`: what
    /// `FeatureEngine::default_datetime` names for the Features API to fix
    /// one interval for a whole `next` chain (#503).
    pub(crate) fn events_default_range_at(
        &self,
        now: DateTime<Utc>,
    ) -> (DateTime<Utc>, DateTime<Utc>) {
        // `events_default_window` is always Some for an events config
        // (resolve sets it unconditionally); the fallback shares the
        // resolve-time constant.
        let window = self
            .config
            .events_default_window
            .unwrap_or_else(|| chrono::Duration::hours(crate::config::DEFAULT_EVENTS_WINDOW_HOURS));
        (now - window, now)
    }
}

impl ds_poll::PollLoop for PostgisEngine {
    fn collection_id(&self) -> &str {
        &self.collection_id
    }

    fn lifecycle(&self) -> &ds_poll::Shutdown {
        &self.shutdown
    }

    fn poll_interval(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.config.metadata_refresh_secs)
    }

    async fn run_poll_loop(&self) {
        self.poll_loop().await;
    }
}

/// The property a GetFeatureInfo pick of an event adds after the ones
/// Features reports (#1446): the event's Features id, `<id>@<time>`, while
/// the pick's own id stays the bare `id_col` value WMS clients already read.
const PICK_FEATURE_ID: &str = "feature_id";

/// One event row of `query::event_projection`'s layout (#1100, #503): what
/// GetFeatureInfo and Features report of an event, decoded in one place.
struct EventRecord {
    time: DateTime<Utc>,
    /// `(lon, lat)`; `None` for a NULL or empty geometry.
    position: Option<(f64, f64)>,
    /// The `id_col` value as text.
    id: String,
    /// `time` as RFC 3339, every requested parameter by name (filtered, as
    /// EDR filters it), `type` from `cloud_indicator_col` and
    /// `peak_current_ka` from `peak_current_col` when declared and no
    /// parameter already reads that column.
    properties: Vec<(String, PropertyValue)>,
}

impl EventRecord {
    fn decode(
        cfg: &PostgisEngineConfig,
        shape: &EventsShape,
        key_refs: &[&str],
        row: &Row,
    ) -> Result<Self, DataServerError> {
        let decode = |what: &str, e: tokio_postgres::Error| {
            DataServerError::Engine(format!("decode event {what}: {e}"))
        };
        let time: DateTime<Utc> = row.try_get("time").map_err(|e| decode("time", e))?;
        let lon: Option<f64> = row.try_get("lon").map_err(|e| decode("lon", e))?;
        let lat: Option<f64> = row.try_get("lat").map_err(|e| decode("lat", e))?;
        let id: Option<String> = row.try_get("mc_id").map_err(|e| decode("id", e))?;
        let number = |value: Option<f64>| value.map_or(PropertyValue::Null, PropertyValue::Float);
        let mut properties = vec![("time".to_string(), PropertyValue::String(rfc3339(time)))];
        for key in key_refs {
            let value: Option<f64> = row.try_get(*key).map_err(|e| decode(key, e))?;
            properties.push((source_key_to_param_name(cfg, key), number(value)));
        }
        if shape.cloud_indicator_col.is_some() {
            let value = row
                .try_get::<_, Option<f64>>("mc_cloud_indicator")
                .map_err(|e| decode("cloud indicator", e))?;
            properties.push(("type".to_string(), strike_type(value)));
        }
        let peak_current_column = shape
            .peak_current_col
            .as_deref()
            .filter(|col| !key_refs.contains(col));
        if peak_current_column.is_some() {
            let value = row
                .try_get::<_, Option<f64>>("mc_peak_current")
                .map_err(|e| decode("peak current", e))?;
            properties.push(("peak_current_ka".to_string(), number(value)));
        }
        Ok(Self {
            time,
            position: lon.zip(lat),
            id: id.unwrap_or_default(),
            properties,
        })
    }

    /// The event's key, `<id>@<time>` ([`crate::feature::EventKey`]): its
    /// Features id.
    fn key(&self) -> crate::feature::EventKey {
        crate::feature::EventKey {
            time: self.time,
            id: self.id.clone(),
        }
    }

    /// The event as a GetFeatureInfo pick (#1100): its id is the bare
    /// `id_col` value, its properties [`Self::decode`]'s and then
    /// [`PICK_FEATURE_ID`], its key, which `/items/{featureId}` reads back
    /// (#1446). `None` for a degenerate geometry, which has no position to
    /// list.
    fn into_picked(self) -> Option<PickedFeature> {
        let (x, y) = self.position?;
        let key = self.key().to_string();
        let mut properties = self.properties;
        properties.push((PICK_FEATURE_ID.to_string(), PropertyValue::String(key)));
        Some(PickedFeature {
            id: self.id,
            geometry: Arc::new(Geometry::Point { x, y }),
            properties,
        })
    }

    /// The event as a Features feature (#503): its id is its key
    /// ([`crate::feature::EventKey`]), its geometry the point, or null for a
    /// degenerate one (listed and counted, as the database counted it).
    fn into_feature(self) -> Feature {
        let key = self.key();
        Feature {
            id: key.to_string(),
            geometry: Arc::new(match self.position {
                Some((x, y)) => Geometry::Point { x, y },
                None => Geometry::Null,
            }),
            properties: Arc::new(self.properties.into_iter().collect()),
            related: Vec::new(),
        }
    }
}

/// An event time as every events surface writes it: RFC 3339 UTC, as many
/// fraction digits as it has (a microsecond time round-trips exactly).
pub(crate) fn rfc3339(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true)
}

/// A strike's `type` from its `cloud_indicator_col` value: 0 cloud-to-ground,
/// 1 intra-cloud, as the README documents the column; any other value as
/// the number it is, a NULL as null.
fn strike_type(value: Option<f64>) -> PropertyValue {
    match value {
        Some(0.0) => PropertyValue::String("cloud-to-ground".into()),
        Some(1.0) => PropertyValue::String("intra-cloud".into()),
        Some(v) => PropertyValue::Float(v),
        None => PropertyValue::Null,
    }
}

/// The pick's region ([`crate::maps::pick_region`]: the picked pixel grown
/// by the strike disc the map draws) as WKT for `ST_GeomFromText(.., 4326)`:
/// one polygon, and when it passes ±180 its copy a turn back as a second,
/// so events stored in −180..=180 on both sides of the antimeridian are
/// found. A bind value, never SQL text.
fn footprint_wkt(pick: &FeaturePick<'_>) -> String {
    let polygon = |ring: &Vec<[f64; 2]>| {
        let points: Vec<String> = ring
            .iter()
            .map(|[lon, lat]| format!("{lon} {lat}"))
            .collect();
        format!("(({}))", points.join(","))
    };
    let rings = crate::maps::pick_region(pick);
    match rings.as_slice() {
        [ring] => format!("POLYGON{}", polygon(ring)),
        rings => format!(
            "MULTIPOLYGON({})",
            rings.iter().map(polygon).collect::<Vec<_>>().join(",")
        ),
    }
}

// ─── EventSource (#549): recent point events for cross-engine joins ─────────

impl ds_core::events::EventSource for PostgisEngine {
    fn covers(&self, bbox: [f64; 4]) -> Option<bool> {
        let [w, s, e, n] = self.config.events()?.coverage_bbox?;
        Some(bbox[0] >= w && bbox[1] >= s && bbox[2] <= e && bbox[3] <= n)
    }

    /// Events-shape window fetch for consumers in OTHER engines (the
    /// nowcast per-cell lightning join): the half-open window `(start,
    /// end]` across the whole table extent, ascending by time, NEWEST kept
    /// when `limit` truncates. Reuses the #504 window SQL and the engine's
    /// sync bridge — the ds-storage calling rules apply (multi-thread
    /// runtime worker only; the background poll runtime qualifies).
    fn recent_events(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<ds_core::events::EventPoint>, DataServerError> {
        self.require_validated()?;
        let Some(shape) = self.config.events() else {
            return Err(DataServerError::Engine(
                "recent_events requires an events-shape postgis collection".into(),
            ));
        };
        let built = build_events_window(shape, (start, end), limit, WindowAttrs::Include)
            .map_err(|e| DataServerError::Engine(format!("build_events_window: {e}")))?;
        let rows = run_single_query_sync(&self.pool, built)?;
        for row in &rows {
            self.check_geometry_row(row)?;
        }
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            let time: DateTime<Utc> = row
                .try_get("time")
                .map_err(|e| DataServerError::Engine(format!("decode event time: {e}")))?;
            let lon: Option<f64> = row
                .try_get("lon")
                .map_err(|e| DataServerError::Engine(format!("decode event lon: {e}")))?;
            let lat: Option<f64> = row
                .try_get("lat")
                .map_err(|e| DataServerError::Engine(format!("decode event lat: {e}")))?;
            // Degenerate geometries (ST_X of POINT EMPTY) skip the event,
            // mirroring the EDR decode path.
            let (Some(lon), Some(lat)) = (lon, lat) else {
                continue;
            };
            // Attribute columns are optional AND nullable, so a missing
            // column and a NULL row both land on None — "not reported",
            // distinct from a reported zero.
            // All three are cast to `double precision` in SQL, so one decode
            // covers smallint / numeric / real source columns alike.
            let num = |name| row.try_get::<_, Option<f64>>(name).ok().flatten();
            let attrs = ds_core::events::EventAttrs {
                cloud_indicator: num("cloud_indicator").map(|v| v as i16),
                peak_current_ka: num("peak_current").map(|v| v as f32),
            };
            out.push(ds_core::events::EventPoint {
                time,
                lon,
                lat,
                attrs,
            });
        }
        // Window SQL orders newest-first (so truncation keeps the newest);
        // the trait contract is ascending.
        out.reverse();
        Ok(out)
    }
}

// ─── Engine trait ────────────────────────────────────────────────────────────

impl EdrEngine for PostgisEngine {
    fn get_locations(&self) -> Result<Arc<LocationSnapshot>, DataServerError> {
        self.reject_invalid_schema()?;
        Ok(Arc::clone(&self.load_meta().locations))
    }

    fn get_parameters(&self) -> Vec<String> {
        self.config
            .parameters
            .iter()
            .map(|p| p.name.clone())
            .collect()
    }

    fn get_parameter_descriptions(&self) -> Arc<ParameterDescriptions> {
        Arc::clone(&self.load_meta().parameters)
    }

    fn get_temporal_extent(&self) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
        self.load_meta().temporal_extent
    }

    fn get_spatial_extent(&self) -> Option<[f64; 4]> {
        self.load_meta().spatial_extent
    }

    fn supported_query_types(&self) -> Vec<String> {
        if self.config.events().is_some() {
            // Events have no stations: no locations, no position (a point
            // has probability zero of hitting an event) — area only.
            return vec!["area".to_string(), "radius".to_string()];
        }
        vec![
            "locations".to_string(),
            "position".to_string(),
            "area".to_string(),
            "radius".to_string(),
        ]
    }

    /// Station shapes answer one `PointSeries` per station, at the cached
    /// location's coordinates: EDR GeoJSON names each (#929). Events are
    /// `Point` coverages with no station, so they stay CoverageJSON only.
    fn serves_station_series(&self) -> bool {
        self.config.events().is_none()
    }

    fn query_location(
        &self,
        location_id: &str,
        datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
        parameters: Option<&[String]>,
        _z: Option<&[f64]>,
        _reference_time: Option<DateTime<Utc>>,
    ) -> Result<CoverageResponse, DataServerError> {
        reject_station_query_on_events(&self.config)?;
        self.require_validated()?;
        let source_keys = resolve_source_keys(&self.config, parameters)?;
        let key_refs: Vec<&str> = source_keys.iter().map(String::as_str).collect();

        // Single-station path: the whole response budget is this station's
        // to spend, so long time series work — the per-query LIMIT bind is
        // rewritten to the remaining budget as queries run.
        let queries = build_location(
            &self.config,
            location_id,
            datetime,
            &key_refs,
            MAX_RESPONSE_VALUES,
        )
        .map_err(|e| DataServerError::Engine(format!("build_location: {e}")))?;

        let (lon, lat) = lookup_station_coords(&self.load_meta(), location_id)?;
        let decoder = RowDecoder::new(&self.config, &key_refs, false)?;
        let rows_per_query = run_queries_budgeted_sync(&self.pool, queries.clone())?;
        Ok(CoverageResponse::Single(assemble_station(
            &decoder,
            location_id,
            lon,
            lat,
            &queries,
            rows_per_query,
        )?))
    }

    fn query_position(
        &self,
        coords: &str,
        datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
        parameters: Option<&[String]>,
        z: Option<&[f64]>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Result<CoverageResponse, DataServerError> {
        reject_station_query_on_events(&self.config)?;
        self.require_validated()?;
        let (lon, lat) = parse_coords(coords)?;
        // Observations-derived modes (A/B) resolve the nearest station in-memory
        // from the cached location set — a scan over a few thousand points is
        // far cheaper than a spatial query over the multi-million-row obs
        // hypertable, and it sees orphans uniformly. Stations-only mode keeps
        // the live `ST_DWithin` path.
        let station_id = if self.config.location_source.uses_observations() {
            nearest_in_memory(&self.load_meta(), lon, lat, DEFAULT_POSITION_RADIUS_M).ok_or_else(
                || {
                    DataServerError::LocationNotFound(format!(
                        "no station within {DEFAULT_POSITION_RADIUS_M:.0} m of ({lon}, {lat})"
                    ))
                },
            )?
        } else {
            resolve_nearest_station(self, &self.config, lon, lat)?
        };
        self.query_location(&station_id, datetime, parameters, z, reference_time)
    }

    fn query_area(
        &self,
        coords: &str,
        datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
        parameters: Option<&[String]>,
        _z: Option<&[f64]>,
        _reference_time: Option<DateTime<Utc>>,
    ) -> Result<CoverageResponse, DataServerError> {
        self.query_area_on(None, coords, datetime, parameters)
    }
}

impl PostgisEngine {
    /// The EDR area query on `path`, or, with `None`, on the path
    /// [`EdrEngine::query_area`] takes: set-based for a `datetime` window of at
    /// most [`SET_BASED_MAX_WINDOW`] and for one the fan-out could not run
    /// (more than [`MAX_AREA_QUERIES`] statements), the per-station fan-out
    /// otherwise and without `datetime` (#1062). Both paths answer the same
    /// coverages in the same order on the same data, with the exceptions
    /// [`run_area_set`] lists; the choice is otherwise cost only.
    ///
    /// Not part of the engine contract: public only so the database tests
    /// can run both paths on one dataset. A forced path skips `area_path`'s
    /// rules, so a forced `SetBased` also reads a request without
    /// `datetime` in one statement. Events collections ignore `path`: they
    /// always run one statement.
    #[doc(hidden)]
    pub fn query_area_on(
        &self,
        path: Option<AreaPath>,
        coords: &str,
        datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
        parameters: Option<&[String]>,
    ) -> Result<CoverageResponse, DataServerError> {
        self.require_validated()?;
        if let ObservationSchema::Events(ev) = &self.config.observations {
            // Clone the shape so the borrow on `self.config` ends here —
            // `query_area_events` needs `&self` too.
            let ev = ev.clone();
            return self.query_area_events(&ev, coords, datetime, parameters);
        }
        let source_keys = resolve_source_keys(&self.config, parameters)?;
        let key_refs: Vec<&str> = source_keys.iter().map(String::as_str).collect();

        // Every mode reads the polygon with the shared parser first, so a
        // polygon it refuses is its 400 before any statement runs (#1494).
        // Observations-derived modes (A/B) select stations in-memory from the
        // cached set with an exact point-in-polygon test (the bbox prefilter
        // is inside `QueryPolygon::contains`; #671). Stations-only mode keeps
        // the live `ST_Within` prefilter, over the polygon written out again.
        let polygon = parse_area_coords(coords)?;
        let stations = if self.config.location_source.uses_observations() {
            let meta = self.load_meta();
            // Same cells × vertices bound the gridded engines apply: every
            // cached station is ray-cast against the ring before `take` can
            // stop it.
            check_mask_budget(meta.locations.len(), &polygon)?;
            stations_in_polygon(&meta.locations, &polygon)
        } else {
            run_stations_in_polygon_sync(self, &self.config, &polygon_wkt(&polygon))?
        };
        if stations.is_empty() {
            return Ok(CoverageResponse::Collection(vec![]));
        }
        check_station_count(stations.len())?;
        let stations = distinct_stations(stations);
        let per_station = area_queries_per_station(&self.config, &key_refs);
        let path = path.unwrap_or_else(|| area_path(datetime, stations.len(), per_station));

        let results = match path {
            AreaPath::SetBased => run_area_set(
                &self.pool,
                &self.pool_key_label,
                &self.config,
                &stations,
                datetime,
                &key_refs,
            )?,
            AreaPath::FanOut => {
                enforce_area_query_count(stations.len(), per_station)?;
                run_area_fanout(
                    &self.pool,
                    &self.pool_key_label,
                    &self.config,
                    &stations,
                    datetime,
                    &key_refs,
                )?
            }
        };
        Ok(CoverageResponse::Collection(results))
    }
}

// ─── helpers ───────────────────────────────────────────────────────────────

/// The observations-derived area prefilter: cached stations inside the
/// polygon (exact point-in-polygon, boundary inclusive; #671). Stops one
/// past the coverage cap — mirrors the SQL path's `LIMIT
/// MAX_STATIONS_IN_POLYGON`, so a huge polygon over a dense dataset never
/// materialises an unbounded Vec just to error out.
fn stations_in_polygon(locations: &[Location], polygon: &QueryPolygon) -> Vec<Location> {
    locations
        .iter()
        .filter(|l| polygon.contains(l.longitude, l.latitude))
        .take(MAX_STATIONS_IN_POLYGON)
        .cloned()
        .collect()
}

/// The prefilter's stations with each id once, at its first place. A
/// stations view without a unique id can list one station twice; both area
/// paths then read it once, so they answer the same coverages (#1062).
fn distinct_stations(mut stations: Vec<Location>) -> Vec<Location> {
    let keep: Vec<bool> = {
        let mut seen = HashSet::with_capacity(stations.len());
        stations
            .iter()
            .map(|s| seen.insert(s.id.as_str()))
            .collect()
    };
    if keep.iter().all(|&k| k) {
        return stations;
    }
    // `retain` visits every element once, in order.
    let mut keep = keep.into_iter();
    stations.retain(|_| keep.next().unwrap_or(true));
    stations
}

/// Both area prefilters (SQL `LIMIT`, in-memory `.take`) fetch
/// [`MAX_STATIONS_IN_POLYGON`] stations, one past
/// [`MAX_AREA_POINT_COVERAGES`]; a full batch means the polygon matched more
/// stations than an answer may hold coverages (#1501), refused here before
/// any observation is read. Within it, the response-value budget bounds the
/// values (#1062). `QueryTooLarge` → HTTP 400 naming the cap.
fn check_station_count(matched: usize) -> Result<(), DataServerError> {
    const { assert!(MAX_STATIONS_IN_POLYGON == MAX_AREA_POINT_COVERAGES + 1) };
    check_area_station_count(matched)
}

/// The path an area query takes when the caller does not force one (#1062).
///
/// - No `datetime`: the fan-out. Every station's whole history is read, and
///   the per-station statements keep their row cap.
/// - A window of at most [`SET_BASED_MAX_WINDOW`] (an instant, each instant
///   of a `datetime` list): set-based, one statement per observation table.
/// - A longer window the fan-out could not run (more than
///   [`MAX_AREA_QUERIES`] statements): set-based, so the value budget decides
///   rather than the statement count.
/// - Any other window: the fan-out, whose parallel `(station, time)` index
///   scans win on long series.
fn area_path(
    datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
    stations: usize,
    queries_per_station: usize,
) -> AreaPath {
    let Some((start, end)) = datetime else {
        return AreaPath::FanOut;
    };
    if end.signed_duration_since(start) <= SET_BASED_MAX_WINDOW
        || stations.saturating_mul(queries_per_station) > MAX_AREA_QUERIES
    {
        AreaPath::SetBased
    } else {
        AreaPath::FanOut
    }
}

/// SQL queries one station contributes to an area fan-out: the
/// `per_parameter` shape runs one query per requested parameter; `long`
/// and `wide` run one query per station regardless of parameter count.
fn area_queries_per_station(cfg: &PostgisEngineConfig, source_keys: &[&str]) -> usize {
    match &cfg.observations {
        ObservationSchema::PerParameter(_) => source_keys.len().max(1),
        _ => 1,
    }
}

/// Bound a fan-out's statements before any of them runs: stations ×
/// per-station queries. This is the dimension the station count and the
/// parameter list multiply into — 8k stations × 1 parameter passes, 8k × 6
/// does not. The set-based path is not bound by it (#1062).
fn enforce_area_query_count(
    stations: usize,
    queries_per_station: usize,
) -> Result<(), DataServerError> {
    let total = stations.saturating_mul(queries_per_station);
    if total > MAX_AREA_QUERIES {
        return Err(DataServerError::QueryTooLarge(format!(
            "area query would fan out {stations} stations × {queries_per_station} parameter queries = {total} SQL queries (max {MAX_AREA_QUERIES}) — narrow the polygon or the parameter list"
        )));
    }
    Ok(())
}

/// The response-budget breach error. One message per shape family so the
/// dimensions named actually exist on the collection being queried.
fn budget_exceeded_for(dimensions: &str) -> DataServerError {
    DataServerError::QueryTooLarge(format!(
        "response would exceed the {MAX_RESPONSE_VALUES}-value budget ({dimensions}) — narrow the time range, the polygon, or the parameter list"
    ))
}

/// Station-shape budget breach (position/location/area fan-out paths).
fn budget_exceeded() -> DataServerError {
    budget_exceeded_for("stations × parameters × timesteps")
}

/// Events-shape budget breach — there are no stations or timesteps here.
/// An answer is bounded by its events, `cap` ([`MAX_AREA_POINT_COVERAGES`]
/// for every request), and by rows × selected parameter columns where that
/// binds first ([`events_area_allowed`]).
fn events_budget_exceeded(values_per_row: usize, cap: usize) -> DataServerError {
    if events_area_allowed(values_per_row, cap) < cap {
        return budget_exceeded_for("events × parameters");
    }
    DataServerError::QueryTooLarge(format!(
        "response would exceed the {cap}-event budget — narrow the time range or the polygon"
    ))
}

/// Station-keyed queries (position, location) are meaningless on an events
/// collection — reject with an actionable pointer at the area query.
fn reject_station_query_on_events(cfg: &PostgisEngineConfig) -> Result<(), DataServerError> {
    if cfg.events().is_some() {
        return Err(DataServerError::InvalidParameter(
            "this collection holds event data with no stations — use the area query".into(),
        ));
    }
    Ok(())
}

/// The source keys an EDR query reads, in request order. The names follow
/// the shared rule (`select_parameters`, #1493): matched case-insensitively
/// against the configured names, each once, and an unknown one is a 400
/// listing them.
fn resolve_source_keys(
    cfg: &PostgisEngineConfig,
    parameters: Option<&[String]>,
) -> Result<Vec<String>, DataServerError> {
    // None or empty-slice both mean "all configured parameters".
    let requested = parameters.unwrap_or(&[]);
    if requested.is_empty() {
        return Ok(cfg
            .parameters
            .iter()
            .map(|p| p.source_key.clone())
            .collect());
    }
    let names: Vec<&str> = cfg.parameters.iter().map(|p| p.name.as_str()).collect();
    let selected = ds_core::edr_engine::select_parameters(Some(requested), &names)?;
    Ok(selected
        .into_iter()
        .filter_map(|name| cfg.parameters.iter().find(|p| p.name == name))
        .map(|p| p.source_key.clone())
        .collect())
}

fn source_key_to_param_name(cfg: &PostgisEngineConfig, key: &str) -> String {
    cfg.parameters
        .iter()
        .find(|p| p.source_key == key)
        .map(|p| p.name.clone())
        .unwrap_or_else(|| key.to_string())
}

fn lookup_station_coords(
    meta: &CollectionMeta,
    location_id: &str,
) -> Result<(f64, f64), DataServerError> {
    let i = *meta
        .station_idx
        .get(location_id)
        .ok_or_else(|| DataServerError::LocationNotFound(location_id.to_string()))?;
    let station = &meta.locations[i];
    Ok((station.longitude, station.latitude))
}

/// Run one station's observation queries sequentially, spending the whole
/// [`MAX_RESPONSE_VALUES`] budget. Before each query the `LIMIT $N` bind is
/// rewritten to the remaining budget (in rows, +1 sentinel), so a breach is
/// detected at the row that crosses the line instead of after an unbounded
/// fetch — this is what lets a single station return a long time series.
fn run_queries_budgeted_sync(
    pool: &DbPool,
    mut queries: Vec<BuiltQuery>,
) -> Result<Vec<Vec<Row>>, DataServerError> {
    let checkouts = Checkouts::current();
    checkouts.block_on(async {
        let client = checkouts.get(pool).await?;
        let mut remaining = MAX_RESPONSE_VALUES;
        let mut out = Vec::with_capacity(queries.len());
        for q in &mut queries {
            let per_row = q.values_per_row.max(1);
            q.set_row_limit(remaining / per_row + 1);
            let rows = client.rows(q).await?;
            let values = rows.len() * per_row;
            if values > remaining {
                return Err(budget_exceeded());
            }
            remaining -= values;
            out.push(rows);
        }
        Ok(out)
    })
}

/// Process-global fan-out limiters, one per pool label
/// ([`PostgisEngine::pool_key_label`]). The connection pool is shared across
/// every collection on the same DSN, so the two-connection headroom must
/// hold across ALL concurrent area requests — a per-request width alone
/// lets two simultaneous fan-outs jointly drain the pool. Total in-flight
/// area stations per pool key ≤ `clamp(pool max_size − 2, 1, 16)`.
/// First-caller-wins on size (matching the pool registry's own rule);
/// entries persist across reloads, which is correct because the pool key
/// identifies the same upstream database.
static FANOUT_LIMITERS: std::sync::OnceLock<
    std::sync::Mutex<HashMap<String, Arc<tokio::sync::Semaphore>>>,
> = std::sync::OnceLock::new();

pub(crate) fn fanout_limiter(pool_key: &str, width: usize) -> Arc<tokio::sync::Semaphore> {
    let map = FANOUT_LIMITERS.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
    map.lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(pool_key.to_string())
        .or_insert_with(|| Arc::new(tokio::sync::Semaphore::new(width)))
        .clone()
}

/// Concurrent bounded fan-out over an area's stations (#115). Width is the
/// pool size minus two-connection headroom (capped at 16, floor 1), and is
/// enforced *globally per pool key* via [`fanout_limiter`]: the pool is
/// shared across every collection on the same DSN, so no combination of
/// concurrent area requests may check out every connection and stall
/// unrelated single-station lookups. Each in-flight station holds one
/// semaphore permit, then one pooled connection (always in that order —
/// permit holders never wait on permits, so there is no circular wait);
/// results keep station order (`buffered`, not `buffer_unordered`) so
/// responses stay deterministic. Rows are charged against the shared
/// [`MAX_RESPONSE_VALUES`] budget as they arrive; each single query
/// additionally keeps the [`MAX_OBSERVATION_ROWS`] cap so the transient
/// row buffer is bounded by fan-out width × cap. The first error cancels
/// the remaining in-flight queries.
///
/// Budget semantics under concurrency: the accumulated total is checked
/// strictly after every query, so a 200 response can never exceed the
/// budget — but up to `width` in-flight stations may each fetch (and then
/// discard) one more capped query's rows after the crossing point, so the
/// *transient DB work* before the 400 can overshoot by ≤ width ×
/// [`MAX_OBSERVATION_ROWS`] rows. The pre-query `load` bail below keeps
/// queued stations from adding to that once a breach is visible.
fn run_area_fanout(
    pool: &DbPool,
    pool_key: &str,
    config: &Arc<PostgisEngineConfig>,
    stations: &[Location],
    datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
    source_keys: &[&str],
) -> Result<Vec<QueryResult>, DataServerError> {
    let width = fanout_width(pool);
    let limiter = fanout_limiter(pool_key, width);
    let decoder = RowDecoder::new(config, source_keys, false)?;
    let decoder = &decoder;
    let spent = AtomicUsize::new(0);
    let checkouts = Checkouts::current();
    let checkouts = &checkouts;
    let results: Vec<Option<QueryResult>> = checkouts.block_on(async {
        futures::stream::iter(stations.iter().map(|station| {
            let config = Arc::clone(config);
            let limiter = Arc::clone(&limiter);
            let spent = &spent;
            async move {
                let _permit = limiter
                    .acquire_owned()
                    .await
                    .map_err(|_| DataServerError::Engine("fanout limiter closed".into()))?;
                let queries = build_location(
                    &config,
                    &station.id,
                    datetime,
                    source_keys,
                    MAX_OBSERVATION_ROWS,
                )
                .map_err(|e| DataServerError::Engine(format!("build_location: {e}")))?;
                let client = checkouts.get(pool).await?;
                let mut rows_per_query = Vec::with_capacity(queries.len());
                for q in &queries {
                    // A sibling already breached the budget — don't add
                    // more DB work to a request that is going to 400.
                    if spent.load(Ordering::Relaxed) > MAX_RESPONSE_VALUES {
                        return Err(budget_exceeded());
                    }
                    let rows = client.rows(q).await?;
                    if rows.len() >= MAX_OBSERVATION_ROWS {
                        // Report VALUES, not rows: a wide-shape row carries
                        // one value per selected column.
                        return Err(DataServerError::QueryTooLarge(format!(
                            "station '{}' alone has {}+ values in the window — narrow the time range, or use the position/location query for long single-station series",
                            station.id,
                            (MAX_OBSERVATION_ROWS - 1) * q.values_per_row.max(1)
                        )));
                    }
                    let values = rows.len() * q.values_per_row.max(1);
                    if spent.fetch_add(values, Ordering::Relaxed) + values > MAX_RESPONSE_VALUES {
                        return Err(budget_exceeded());
                    }
                    rows_per_query.push(rows);
                }
                drop(client);
                // A single-station gap inside an area window is expected
                // (sparse stations, retired sensors, missing parameter for
                // that station). Skip it rather than 404'ing the whole
                // request. Real errors still propagate.
                match assemble_station(
                    decoder,
                    &station.id,
                    station.longitude,
                    station.latitude,
                    &queries,
                    rows_per_query,
                ) {
                    Ok(qr) => Ok(Some(qr)),
                    Err(DataServerError::LocationNotFound(_)) => Ok(None),
                    Err(e) => Err(e),
                }
            }
        }))
        .buffered(width)
        .try_collect()
        .await
    })?;
    Ok(results.into_iter().flatten().collect())
}

/// Area connections one pool key may hold at once: the pool size minus a
/// two-connection headroom, between 1 and 16.
pub(crate) fn fanout_width(pool: &DbPool) -> usize {
    (pool.status().max_size.saturating_sub(2)).clamp(1, 16)
}

/// The set-based area path (#1062): every station in `stations` read by one
/// statement per observation table (`long`/`wide` one, `per_parameter` one
/// per parameter), run in turn on one pooled connection that holds one of the
/// pool key's [`fanout_limiter`] permits, so area requests together keep the
/// pool's headroom whichever path they take.
///
/// Rows stream in ordered by station and time and are charged against
/// [`MAX_RESPONSE_VALUES`] as they arrive: each statement's `LIMIT` is the
/// remaining budget in rows plus a sentinel row, so the server stops one row
/// past it, and the row that crosses the budget is the 400. Each row is
/// decoded into its station's series at once (no `Row` is kept), by the
/// same [`RowDecoder`] the fan-out uses, and the coverages are assembled in
/// `stations` order, so both paths answer the same coverages in the same
/// order. A station with no row in the window is left out, as in the
/// fan-out.
///
/// Where the two paths differ:
/// - No per-station row cap: that bounds the fan-out's concurrent buffers,
///   and here the budget bounds the whole response. A station with more
///   than [`MAX_OBSERVATION_ROWS`] rows in the window is served here and is
///   the fan-out's 400.
/// - Rows are matched to stations by `<fk>::text`. A foreign key whose
///   comparison ignores what its text keeps (`citext` ignores case) can
///   match `= ANY` under a spelling other than the requested id's; such
///   rows are skipped with a WARN, while the fan-out keeps them under the
///   requested id.
///
/// `stations` holds each id once (`distinct_stations`); a repeated id would
/// keep its first place.
///
/// Memory: besides the rows' series, a station costs about 200 bytes here
/// (the id list, the id index and a series slot), on top of the
/// prefilter's `Location` (see [`MAX_STATIONS_IN_POLYGON`]).
fn run_area_set(
    pool: &DbPool,
    pool_key: &str,
    config: &PostgisEngineConfig,
    stations: &[Location],
    datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
    source_keys: &[&str],
) -> Result<Vec<QueryResult>, DataServerError> {
    let ids: Arc<Vec<String>> = Arc::new(stations.iter().map(|s| s.id.clone()).collect());
    let mut queries = build_area_set(config, &ids, datetime, source_keys, MAX_RESPONSE_VALUES)
        .map_err(|e| DataServerError::Engine(format!("build_area_set: {e}")))?;
    let decoder = RowDecoder::new(config, source_keys, true)?;
    // Position of each station id in `stations`, so the coverages come out
    // in the prefilter's order whatever order the database sorts ids in.
    let mut index: HashMap<&str, usize> = HashMap::with_capacity(stations.len());
    for (i, station) in stations.iter().enumerate() {
        index.entry(station.id.as_str()).or_insert(i);
    }
    let mut series: Vec<Option<StationRows>> = std::iter::repeat_with(|| None)
        .take(stations.len())
        .collect();
    let limiter = fanout_limiter(pool_key, fanout_width(pool));
    let checkouts = Checkouts::current();
    let unmatched = checkouts.block_on(async {
        let _permit = limiter
            .acquire()
            .await
            .map_err(|_| DataServerError::Engine("fanout limiter closed".into()))?;
        let client = checkouts.get(pool).await?;
        let mut remaining = MAX_RESPONSE_VALUES;
        let mut unmatched = 0usize;
        for i in 0..queries.len() {
            let per_row = queries[i].values_per_row.max(1);
            queries[i].set_row_limit(remaining / per_row + 1);
            let q = &queries[i];
            // The statement runs until its last row is read.
            client
                .run(q, async {
                    let rows = client
                        .query_raw(&q.sql, params_as_refs(&q.params))
                        .await
                        .map_err(|e| map_pg_error(e, q))?;
                    futures::pin_mut!(rows);
                    while let Some(row) = rows.try_next().await.map_err(|e| map_pg_error(e, q))? {
                        if per_row > remaining {
                            return Err(budget_exceeded());
                        }
                        remaining -= per_row;
                        let id: &str = row
                            .try_get(0)
                            .map_err(|e| DataServerError::Engine(format!("decode station: {e}")))?;
                        let Some(&at) = index.get(id) else {
                            unmatched += 1;
                            continue;
                        };
                        let station = series[at].get_or_insert_with(|| decoder.station(&queries));
                        decoder.push(station, q, &row)?;
                    }
                    Ok::<_, DataServerError>(())
                })
                .await?;
        }
        Ok::<_, DataServerError>(unmatched)
    })?;
    if unmatched > 0 {
        // `<fk>::text` of a row did not spell any requested id, as a column
        // type whose text form differs from its comparison (citext) would.
        tracing::warn!(
            pool_key,
            unmatched,
            "postgis: set-based area rows whose station id matched no requested station were skipped"
        );
    }

    let mut out = Vec::new();
    for (station, rows) in stations.iter().zip(series) {
        let Some(rows) = rows else {
            continue;
        };
        match decoder.finish(&station.id, station.longitude, station.latitude, rows) {
            Ok(qr) => out.push(qr),
            Err(DataServerError::LocationNotFound(_)) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(out)
}

/// Run one built query on a pooled connection (sync bridge). Used by the
/// events area path — a single statement, no fan-out, no budget rewrite
/// (the LIMIT bind already carries the budget sentinel).
fn run_single_query_sync(pool: &DbPool, built: BuiltQuery) -> Result<Vec<Row>, DataServerError> {
    let checkouts = Checkouts::current();
    checkouts.block_on(async { checkouts.get(pool).await?.rows(&built).await })
}

/// An event key's id bound in its column's type (#503).
#[derive(Debug, PartialEq)]
enum EventIdBind {
    I64(i64),
    I32(i32),
    I16(i16),
    Text(String),
}

impl EventIdBind {
    /// `id` in the type PostgreSQL gave `$2` (the id column's); `None` for a
    /// type this engine binds as text instead. An integer is taken only in
    /// the form the column writes it (`17`, never `017` or `+17`), so one
    /// event has one id; `Some(None)` is an id no row of the column has.
    fn of(ty: &tokio_postgres::types::Type, id: &str) -> Option<Option<Self>> {
        use tokio_postgres::types::Type;
        fn canonical<T: std::str::FromStr + ToString>(id: &str) -> Option<T> {
            id.parse::<T>().ok().filter(|v| v.to_string() == id)
        }
        Some(match *ty {
            Type::INT8 => canonical(id).map(Self::I64),
            Type::INT4 => canonical(id).map(Self::I32),
            Type::INT2 => canonical(id).map(Self::I16),
            Type::TEXT | Type::VARCHAR | Type::BPCHAR | Type::NAME => {
                Some(Self::Text(id.to_string()))
            }
            _ => return None,
        })
    }

    fn as_sql(&self) -> &(dyn tokio_postgres::types::ToSql + Sync) {
        match self {
            Self::I64(v) => v,
            Self::I32(v) => v,
            Self::I16(v) => v,
            Self::Text(v) => v,
        }
    }
}

/// The rows of an event key (#503), on one pooled connection. `column`
/// compares the bare id column (`EventIdMatch::Column`): preparing it types
/// `$2` as that column, and an integer or text column gets the id in its
/// own type, so `(time, id)` is one equality on the table's primary key.
/// An id that type cannot hold (`abc` for a `bigint`) is no event: no rows,
/// without executing. Any other column type runs `text` instead, the id
/// compared as text after the time index's probe.
fn run_event_by_key_sync(
    pool: &DbPool,
    column: BuiltQuery,
    text: BuiltQuery,
    id: &str,
) -> Result<Vec<Row>, DataServerError> {
    let checkouts = Checkouts::current();
    checkouts.block_on(async {
        let client = checkouts.get(pool).await?;
        let statement = client
            .run(&column, client.prepare(&column.sql))
            .await
            .map_err(|e| map_pg_error(e, &column))?;
        let bind = statement
            .params()
            .get(1)
            .and_then(|ty| EventIdBind::of(ty, id));
        match bind {
            Some(Some(bind)) => {
                let mut refs = params_as_refs(&column.params);
                refs[1] = bind.as_sql();
                client
                    .run(&column, client.query(&statement, &refs))
                    .await
                    .map_err(|e| map_pg_error(e, &column))
            }
            Some(None) => Ok(Vec::new()),
            None => client.rows(&text).await,
        }
    })
}

fn run_stations_in_polygon_sync(
    engine: &PostgisEngine,
    cfg: &PostgisEngineConfig,
    polygon_wkt: &str,
) -> Result<Vec<Location>, DataServerError> {
    let built = build_stations_in_polygon(cfg, polygon_wkt)
        .map_err(|e| DataServerError::Engine(format!("build_stations_in_polygon: {e}")))?;
    let checkouts = Checkouts::current();
    let rows =
        checkouts.block_on(async { checkouts.get(&engine.pool).await?.rows(&built).await })?;

    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        engine.check_geometry_row(row)?;
        let id: String = row
            .try_get("id")
            .map_err(|e| DataServerError::Engine(format!("decode station id: {e}")))?;
        let label: String = row
            .try_get("label")
            .map_err(|e| DataServerError::Engine(format!("decode station label: {e}")))?;
        let lat: f64 = row
            .try_get("lat")
            .map_err(|e| DataServerError::Engine(format!("decode lat: {e}")))?;
        let lon: f64 = row
            .try_get("lon")
            .map_err(|e| DataServerError::Engine(format!("decode lon: {e}")))?;
        out.push(Location {
            id,
            label,
            latitude: lat,
            longitude: lon,
        });
    }
    Ok(out)
}

fn resolve_nearest_station(
    engine: &PostgisEngine,
    cfg: &PostgisEngineConfig,
    lon: f64,
    lat: f64,
) -> Result<String, DataServerError> {
    let built = build_position(cfg, lon, lat, DEFAULT_POSITION_RADIUS_M)
        .map_err(|e| DataServerError::Engine(format!("build_position: {e}")))?;
    let checkouts = Checkouts::current();
    let row =
        checkouts.block_on(async { checkouts.get(&engine.pool).await?.row_opt(&built).await })?;
    let Some(row) = row else {
        return Err(DataServerError::LocationNotFound(format!(
            "no station within {DEFAULT_POSITION_RADIUS_M:.0} m of ({lon}, {lat})"
        )));
    };
    engine.check_geometry_row(&row)?;
    let id: String = row
        .try_get("id")
        .map_err(|e| DataServerError::Engine(format!("decode station id: {e}")))?;
    Ok(id)
}

// ─── in-memory station selection (observations-derived modes) ──────────────

/// Nearest cached location to `(lon, lat)` within `radius_m` metres, by
/// great-circle distance. Used by `query_position` in the observations-derived
/// modes (A/B) — a linear scan over the cached set (a few thousand points)
/// instead of a spatial query against the obs hypertable. Returns the
/// location id, or `None` when nothing is in range. Of equally near stations
/// the first id in byte order wins, as in [`build_position`], so the answer
/// does not follow the list's order.
fn nearest_in_memory(meta: &CollectionMeta, lon: f64, lat: f64, radius_m: f64) -> Option<String> {
    let mut best: Option<(f64, &str)> = None;
    for loc in meta.locations.iter() {
        let d = haversine_m(lat, lon, loc.latitude, loc.longitude);
        let id = loc.id.as_str();
        if d <= radius_m && best.is_none_or(|(bd, bid)| d < bd || (d == bd && id < bid)) {
            best = Some((d, id));
        }
    }
    best.map(|(_, id)| id.to_string())
}

/// Great-circle distance in metres (haversine). Mirrors PostGIS
/// `ST_Distance(::geography)` closely enough for nearest-station selection
/// (both are great-circle; not byte-identical).
fn haversine_m(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    const EARTH_RADIUS_M: f64 = 6_371_000.0;
    let (p1, p2) = (lat1.to_radians(), lat2.to_radians());
    let dlat = (lat2 - lat1).to_radians();
    let dlon = (lon2 - lon1).to_radians();
    let a = (dlat / 2.0).sin().powi(2) + p1.cos() * p2.cos() * (dlon / 2.0).sin().powi(2);
    2.0 * EARTH_RADIUS_M * a.sqrt().atan2((1.0 - a).sqrt())
}

/// The error a failed statement answers (#1446), logged at WARN with its SQL
/// template and the database's error, neither of which reaches the client.
/// A statement the database canceled (SQLSTATE 57014, `query_canceled`:
/// the role's `statement_timeout`, or an operator's cancel) is
/// [`DataServerError::DeadlineExceeded`], the answer every engine gives a
/// read past its time budget: 503 with `Retry-After: 1`, EDR's 504. Any
/// other database error is the opaque 500.
pub(crate) fn map_pg_error(e: tokio_postgres::Error, q: &BuiltQuery) -> DataServerError {
    let error = pg_error(e.code());
    // Keep the SQL template out of the client-facing message; only log it.
    if matches!(error, DataServerError::DeadlineExceeded) {
        tracing::warn!(
            sql = %q.sql,
            n_params = q.params.len(),
            error = %e,
            "postgis query canceled (statement timeout)"
        );
    } else {
        tracing::warn!(
            sql = %q.sql,
            n_params = q.params.len(),
            error = %e,
            "postgis query failed"
        );
    }
    error
}

/// [`map_pg_error`]'s answer for a database error of SQLSTATE `code`
/// (`None` for a connection or protocol error, which has none).
fn pg_error(code: Option<&tokio_postgres::error::SqlState>) -> DataServerError {
    if code == Some(&tokio_postgres::error::SqlState::QUERY_CANCELED) {
        DataServerError::DeadlineExceeded
    } else {
        DataServerError::Engine("database query failed".into())
    }
}

// ─── row assembly ──────────────────────────────────────────────────────────

/// One station's observations decoded from its rows, before they become a
/// coverage. Rows are decoded as they arrive, so no `Row` outlives its
/// decoding.
#[derive(Debug, Default)]
struct StationRows {
    rows: usize,
    /// `long` and `per_parameter`: one `(time, value)` series per source key,
    /// in row order.
    series: HashMap<String, ParamSeries>,
    /// `wide`: the row times, and one value column per selected source key.
    times: Vec<DateTime<Utc>>,
    columns: Vec<Vec<Option<f64>>>,
}

/// Decodes observation rows into a station's series and assembles its
/// coverage. The single-station, fan-out and set-based statements select the
/// same columns in the same order, a set-based row led by the station id
/// (#1062), so every path fills a station through these same steps and the
/// same rows give the same coverage whichever path fetched them.
struct RowDecoder<'a> {
    cfg: &'a PostgisEngineConfig,
    /// The selected source keys in projection order: the `wide` value
    /// columns.
    keys: &'a [&'a str],
    /// Column index of the time, the first observation column.
    first: usize,
}

impl<'a> RowDecoder<'a> {
    fn new(
        cfg: &'a PostgisEngineConfig,
        keys: &'a [&'a str],
        set_based: bool,
    ) -> Result<Self, DataServerError> {
        if matches!(cfg.observations, ObservationSchema::Events(_)) {
            // Events never reach the station assembly path — their area
            // query assembles Point coverages via `assemble_event_coverages`.
            return Err(DataServerError::Engine(
                "events shape has no station-keyed assembly".into(),
            ));
        }
        Ok(Self {
            cfg,
            keys,
            first: first_observation_column(set_based),
        })
    }

    /// An empty station. `per_parameter` starts with a series per query, so a
    /// parameter whose table has no row in the window is a range of nulls;
    /// `wide` with a column per selected key.
    fn station(&self, queries: &[BuiltQuery]) -> StationRows {
        let mut station = StationRows::default();
        match &self.cfg.observations {
            ObservationSchema::PerParameter(_) => {
                for key in queries.iter().filter_map(|q| q.parameter.as_ref()) {
                    station.series.entry(key.clone()).or_default();
                }
            }
            ObservationSchema::Wide(_) => station.columns = vec![Vec::new(); self.keys.len()],
            ObservationSchema::Long(_) | ObservationSchema::Events(_) => {}
        }
        station
    }

    /// Decode one row of `query` into `station`.
    fn push(
        &self,
        station: &mut StationRows,
        query: &BuiltQuery,
        row: &Row,
    ) -> Result<(), DataServerError> {
        let i = self.first;
        let time: DateTime<Utc> = row
            .try_get(i)
            .map_err(|e| DataServerError::Engine(format!("decode time: {e}")))?;
        match &self.cfg.observations {
            ObservationSchema::Long(_) => {
                let key: String = row
                    .try_get(i + 1)
                    .map_err(|e| DataServerError::Engine(format!("decode parameter: {e}")))?;
                let value: Option<f64> = row
                    .try_get(i + 2)
                    .map_err(|e| DataServerError::Engine(format!("decode value: {e}")))?;
                station.series.entry(key).or_default().push((time, value));
            }
            ObservationSchema::Wide(_) => {
                station.times.push(time);
                for (k, column) in station.columns.iter_mut().enumerate() {
                    let value: Option<f64> = row.try_get(i + 1 + k).map_err(|e| {
                        DataServerError::Engine(format!("decode {}: {e}", self.keys[k]))
                    })?;
                    column.push(value);
                }
            }
            ObservationSchema::PerParameter(_) => {
                let Some(key) = query.parameter.as_deref() else {
                    return Err(DataServerError::Engine(
                        "per_parameter query missing parameter tag".into(),
                    ));
                };
                let value: Option<f64> = row
                    .try_get(i + 1)
                    .map_err(|e| DataServerError::Engine(format!("decode value: {e}")))?;
                match station.series.get_mut(key) {
                    Some(series) => series.push((time, value)),
                    None => {
                        station.series.insert(key.to_string(), vec![(time, value)]);
                    }
                }
            }
            ObservationSchema::Events(_) => {
                return Err(DataServerError::Engine(
                    "events shape has no station-keyed assembly".into(),
                ))
            }
        }
        station.rows += 1;
        Ok(())
    }

    /// The station's `PointSeries` coverage. No row in the window is a
    /// `LocationNotFound`: the single-station path's 404, a station the area
    /// paths leave out.
    fn finish(
        &self,
        station_id: &str,
        lon: f64,
        lat: f64,
        station: StationRows,
    ) -> Result<QueryResult, DataServerError> {
        if station.rows == 0 {
            // Match CsvEngine: station exists but has no data in the queried
            // window ⇒ 404. Better than emitting an empty PointSeries (which
            // fails CoverageJSON schema validation).
            return Err(DataServerError::LocationNotFound(format!(
                "{station_id} (no data in time range)"
            )));
        }
        match &self.cfg.observations {
            ObservationSchema::Wide(_) => Ok(wide_coverage(
                self.cfg,
                lon,
                lat,
                self.keys,
                station.times,
                station.columns,
            )),
            _ => Ok(series_coverage(self.cfg, lon, lat, station.series)),
        }
    }
}

/// Decode one station's rows, query by query, and assemble its coverage:
/// the single-station and fan-out paths.
fn assemble_station(
    decoder: &RowDecoder<'_>,
    station_id: &str,
    lon: f64,
    lat: f64,
    queries: &[BuiltQuery],
    rows_per_query: Vec<Vec<Row>>,
) -> Result<QueryResult, DataServerError> {
    let mut station = decoder.station(queries);
    for (query, rows) in queries.iter().zip(&rows_per_query) {
        for row in rows {
            decoder.push(&mut station, query, row)?;
        }
    }
    decoder.finish(station_id, lon, lat, station)
}

/// The descriptor of a configured parameter, or a bare one named after it.
fn parameter_description(cfg: &PostgisEngineConfig, pname: &str) -> ParameterDescription {
    cfg.parameters
        .iter()
        .find(|p| p.name == pname)
        .map(|p| ParameterDescription {
            label: p.label.clone(),
            unit: p.unit.clone(),
            observed_property: p.observed_property.clone(),
            standard_name: None,
        })
        .unwrap_or_else(|| ParameterDescription {
            label: pname.to_string(),
            unit: String::new(),
            observed_property: pname.to_string(),
            standard_name: None,
        })
}

// ─── event row assembly (events shape) ──────────────────────────────────────

/// One decoded event row: `(time, lon, lat)` plus one optional value per
/// requested source_key, in request order.
struct EventRow {
    time: DateTime<Utc>,
    lon: f64,
    lat: f64,
    values: Vec<Option<f64>>,
}

fn decode_event_rows(rows: &[Row], source_keys: &[&str]) -> Result<Vec<EventRow>, DataServerError> {
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let time: DateTime<Utc> = row
            .try_get("time")
            .map_err(|e| DataServerError::Engine(format!("decode event time: {e}")))?;
        // NULL geometries never pass the WHERE clause (`NULL && x` is NULL),
        // but ST_X/ST_Y are still NULL for degenerate geometries such as
        // `POINT EMPTY` — skip the row instead of failing the whole request.
        let lon: Option<f64> = row
            .try_get("lon")
            .map_err(|e| DataServerError::Engine(format!("decode event lon: {e}")))?;
        let lat: Option<f64> = row
            .try_get("lat")
            .map_err(|e| DataServerError::Engine(format!("decode event lat: {e}")))?;
        let (Some(lon), Some(lat)) = (lon, lat) else {
            continue;
        };
        let mut values = Vec::with_capacity(source_keys.len());
        for key in source_keys {
            let v: Option<f64> = row
                .try_get(*key)
                .map_err(|e| DataServerError::Engine(format!("decode event {key}: {e}")))?;
            values.push(v);
        }
        out.push(EventRow {
            time,
            lon,
            lat,
            values,
        });
    }
    Ok(out)
}

/// One `Point` coverage per event: single-value x/y/t axes and a 0-d scalar
/// range per parameter (`shape`/`axis_names` empty — the CoverageJSON scalar
/// form). Serialised as a `CoverageCollection` with `domainType: "Point"`.
fn assemble_event_coverages(
    cfg: &PostgisEngineConfig,
    source_keys: &[&str],
    events: Vec<EventRow>,
) -> Vec<QueryResult> {
    // Descriptor per requested key, resolved once — every event coverage
    // shares them (the API layer hoists parameters to collection level).
    let descs: Vec<(String, ParameterDescription)> = source_keys
        .iter()
        .map(|key| {
            let pname = source_key_to_param_name(cfg, key);
            let desc = parameter_description(cfg, &pname);
            (pname, desc)
        })
        .collect();

    events
        .into_iter()
        .map(|ev| {
            let mut parameters = HashMap::with_capacity(descs.len());
            let mut ranges = HashMap::with_capacity(descs.len());
            for ((pname, desc), v) in descs.iter().zip(&ev.values) {
                parameters.insert(pname.clone(), desc.clone());
                ranges.insert(
                    pname.clone(),
                    NdArray {
                        shape: vec![],
                        axis_names: vec![],
                        values: vec![*v],
                        precision: ValuePrecision::F64,
                    },
                );
            }
            QueryResult {
                domain: DomainDescription::Point {
                    x: ev.lon,
                    y: ev.lat,
                    t: Some(ev.time),
                    z: None,
                },
                parameters,
                ranges,
            }
        })
        .collect()
}

/// `long` and `per_parameter`: one series per source key on the union of
/// their times, sorted; a key without a value at a time is null there, and of
/// two values at one time the later row wins.
fn series_coverage(
    cfg: &PostgisEngineConfig,
    lon: f64,
    lat: f64,
    per_param: HashMap<String, ParamSeries>,
) -> QueryResult {
    let mut all_times: Vec<DateTime<Utc>> = per_param
        .values()
        .flat_map(|rows| rows.iter().map(|(t, _)| *t))
        .collect();
    all_times.sort_unstable();
    all_times.dedup();

    let mut param_descs = HashMap::new();
    let mut ranges = HashMap::new();
    for (source_key, rows) in per_param {
        let pname = source_key_to_param_name(cfg, &source_key);
        let desc = parameter_description(cfg, &pname);
        let row_map: HashMap<DateTime<Utc>, Option<f64>> = rows.into_iter().collect();
        let values: Vec<Option<f64>> = all_times
            .iter()
            .map(|t| row_map.get(t).copied().unwrap_or(None))
            .collect();
        let n = values.len();
        ranges.insert(
            pname.clone(),
            NdArray {
                shape: vec![n],
                axis_names: vec!["t".into()],
                values,
                precision: ValuePrecision::F64,
            },
        );
        param_descs.insert(pname, desc);
    }

    QueryResult {
        domain: DomainDescription::PointSeries {
            x: lon,
            y: lat,
            t: all_times,
            z: None,
        },
        parameters: param_descs,
        ranges,
    }
}

/// `wide`: the row times as they came (ordered by time in SQL), and one
/// range per selected key.
fn wide_coverage(
    cfg: &PostgisEngineConfig,
    lon: f64,
    lat: f64,
    keys: &[&str],
    times: Vec<DateTime<Utc>>,
    columns: Vec<Vec<Option<f64>>>,
) -> QueryResult {
    let mut param_descs = HashMap::new();
    let mut ranges = HashMap::new();
    for (key, values) in keys.iter().zip(columns) {
        let pname = source_key_to_param_name(cfg, key);
        let desc = parameter_description(cfg, &pname);
        let n = values.len();
        ranges.insert(
            pname.clone(),
            NdArray {
                shape: vec![n],
                axis_names: vec!["t".into()],
                values,
                precision: ValuePrecision::F64,
            },
        );
        param_descs.insert(pname, desc);
    }

    QueryResult {
        domain: DomainDescription::PointSeries {
            x: lon,
            y: lat,
            t: times,
            z: None,
        },
        parameters: param_descs,
        ranges,
    }
}

// ─── area polygons for PostGIS ─────────────────────────────────────────────

/// An area's `coords` as the WKT PostGIS tests events against, a bind of
/// `ST_GeomFromText(.., 4326)`, never SQL text. The shared
/// [`parse_area_coords`] reads it first, so a polygon it refuses is its 400,
/// with the length and vertex caps every engine applies, before any
/// statement runs (#1494): PostGIS never sees text it could fail to parse,
/// which it would answer with an error the API hides as a 500. The polygon
/// is then written out again by [`polygon_wkt`].
fn area_wkt(coords: &str) -> Result<String, DataServerError> {
    parse_area_coords(coords).map(|polygon| polygon_wkt(&polygon))
}

/// A polygon of [`parse_area_coords`] as WKT PostGIS reads: `POLYGON((x
/// y,…),(…))`, each ring by [`ring_wkt`], the numbers as Rust writes an
/// `f64` (the shortest text that reads back as the same value, without an
/// exponent).
///
/// The `west,south,east,north` form across the antimeridian (`west >
/// east`) is its box's two halves, a `MULTIPOLYGON` on either side of ±180,
/// as [`footprint_wkt`] writes a pick across it: PostGIS compares
/// longitudes as plane numbers, so the ring itself would be the box the
/// other way round the Earth. It is the only polygon the parser returns
/// across the seam, since a WKT ring's box is its own least and greatest
/// longitude.
fn polygon_wkt(polygon: &QueryPolygon) -> String {
    let bbox = &polygon.bbox;
    if bbox.crosses_antimeridian() {
        let half = |west: f64, east: f64| {
            ring_wkt(&[
                [west, bbox.south],
                [east, bbox.south],
                [east, bbox.north],
                [west, bbox.north],
            ])
        };
        return format!(
            "MULTIPOLYGON(({}),({}))",
            half(bbox.west, 180.0),
            half(-180.0, bbox.east)
        );
    }
    let rings: Vec<String> = std::iter::once(&polygon.exterior)
        .chain(&polygon.holes)
        .map(|ring| ring_wkt(ring))
        .collect();
    format!("POLYGON({})", rings.join(","))
}

/// One ring, `(x y,…)`, as PostGIS takes it: closed, and of at least four
/// points. The shared parser takes a ring of three pairs or more, closed or
/// not, and every engine reads it closed. So the first point is written
/// again at the end unless the last one is the same value, bit for bit
/// (PostGIS compares the two bytewise, so `-0` does not close a ring opened
/// at `0`), and once more while the ring is short of four points: the same
/// point set either way.
fn ring_wkt(ring: &[[f64; 2]]) -> String {
    // The parser's rings hold three points or more; an empty one is
    // written empty rather than panicking.
    let Some(&first) = ring.first() else {
        return "()".to_string();
    };
    let is_first =
        |p: &[f64; 2]| p[0].to_bits() == first[0].to_bits() && p[1].to_bits() == first[1].to_bits();
    let mut points = ring.to_vec();
    if !ring.last().is_some_and(is_first) {
        points.push(first);
    }
    while points.len() < 4 {
        points.push(first);
    }
    let text: Vec<String> = points.iter().map(|[x, y]| format!("{x} {y}")).collect();
    format!("({})", text.join(","))
}

// ─── coord parsing (WKT POINT or "lon,lat") ────────────────────────────────

/// `(lon, lat)` of a WKT `POINT` or `lon,lat` pair: the shared ds-core
/// parser, so a direct engine call gets the same finite and range checks
/// as the HTTP boundary (#535). Note the order: ds-core returns
/// `(lat, lon)`.
fn parse_coords(coords: &str) -> Result<(f64, f64), DataServerError> {
    let (lat, lon) = ds_core::feature::parse_point_coords(coords)?;
    Ok((lon, lat))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_coords_wkt_point() {
        assert_eq!(parse_coords("POINT(24.9 60.2)").unwrap(), (24.9, 60.2));
        assert_eq!(parse_coords("POINT (24.9 60.2)").unwrap(), (24.9, 60.2));
    }

    #[test]
    fn parse_coords_comma() {
        assert_eq!(parse_coords("24.9,60.2").unwrap(), (24.9, 60.2));
        assert_eq!(parse_coords(" 24.9 , 60.2 ").unwrap(), (24.9, 60.2));
    }

    #[test]
    fn parse_coords_garbage_rejected() {
        assert!(parse_coords("garbage").is_err());
        assert!(parse_coords("POINT(24.9)").is_err());
    }

    /// Direct engine calls get the HTTP boundary's checks too (#535).
    #[test]
    fn parse_coords_rejects_non_finite_and_out_of_range() {
        for bad in [
            "POINT(NaN 60)",
            "POINT(24.9 inf)",
            "POINT(181 60)",
            "24.9,91",
            "-180.5,0",
        ] {
            assert!(parse_coords(bad).is_err(), "{bad}");
        }
        assert_eq!(parse_coords("POINT(-180 -90)").unwrap(), (-180.0, -90.0));
    }

    // ---- #1494: area polygons are parsed before PostGIS sees them --------

    /// Every spelling the shared parser reads is written out in one: the
    /// keyword in capitals, no spaces but between a point's numbers, each
    /// ring closed, holes kept, the bbox form as its closed rectangle.
    #[test]
    fn area_wkt_writes_the_parsed_polygon() {
        let canonical = "POLYGON((24 60,25 60,25 61,24 61,24 60))";
        for spelling in [
            canonical,
            "POLYGON((24 60, 25 60, 25 61, 24 61, 24 60))",
            "POLYGON ((24 60, 25 60, 25 61, 24 61, 24 60))",
            "polygon((24 60,25 60,25 61,24 61,24 60))",
            "Polygon ( ( 24 60 , 25 60 , 25 61 , 24 61 , 24 60 ) )",
            "  POLYGON((24.0 60.0,25 60,25 61,24 61,24 60))  ",
            // Open: every engine reads a ring closed.
            "POLYGON((24 60, 25 60, 25 61, 24 61))",
        ] {
            assert_eq!(area_wkt(spelling).unwrap(), canonical, "{spelling}");
        }
        assert_eq!(
            area_wkt("POLYGON ((0 0, 20 0, 20 20, 0 20, 0 0), (5 5, 15 5, 15 15, 5 15))").unwrap(),
            "POLYGON((0 0,20 0,20 20,0 20,0 0),(5 5,15 5,15 15,5 15,5 5))"
        );
        assert_eq!(
            area_wkt("0,0,10,10").unwrap(),
            "POLYGON((0 0,10 0,10 10,0 10,0 0))"
        );
        // Numbers read back as the same value: shortest text, no exponent.
        assert_eq!(
            area_wkt("POLYGON((24.1 60, 1e-5 60, 25 6.1e1))").unwrap(),
            "POLYGON((24.1 60,0.00001 60,25 61,24.1 60))"
        );
    }

    /// PostGIS refuses a ring that is not closed bytewise, or holds fewer
    /// than four points, where the shared parser reads one: the writer closes
    /// it so PostGIS reads the same point set.
    #[test]
    fn area_wkt_writes_rings_postgis_reads() {
        // Three pairs, closed: the first point once more.
        assert_eq!(
            area_wkt("POLYGON((24 60, 25 61, 24 60))").unwrap(),
            "POLYGON((24 60,25 61,24 60,24 60))"
        );
        // Three pairs, open: closed, four points.
        assert_eq!(
            area_wkt("POLYGON((24 60, 25 60, 25 61))").unwrap(),
            "POLYGON((24 60,25 60,25 61,24 60))"
        );
        // `-0` equals `0` but is not the same bytes, so it does not close a
        // ring opened at `0`.
        assert_eq!(
            area_wkt("POLYGON((0 0, 1 0, 1 1, -0 0))").unwrap(),
            "POLYGON((0 0,1 0,1 1,-0 0,0 0))"
        );
    }

    /// The bbox form across the antimeridian is its two halves, one on each
    /// side of ±180, so PostGIS finds what the in-memory test finds.
    #[test]
    fn area_wkt_splits_a_box_across_the_antimeridian() {
        assert_eq!(
            area_wkt("170,10,-170,20").unwrap(),
            "MULTIPOLYGON(((170 10,180 10,180 20,170 20,170 10)),\
             ((-180 10,-170 10,-170 20,-180 20,-180 10)))"
        );
        // A polygon ring never crosses: its box is its own least and greatest
        // longitude, as `QueryPolygon::contains` reads it.
        assert_eq!(
            area_wkt("POLYGON((170 10, -170 10, -170 20, 170 20, 170 10))").unwrap(),
            "POLYGON((170 10,-170 10,-170 20,170 20,170 10))"
        );
    }

    /// What the shared parser refuses is refused with its own message,
    /// a 400: malformed text, Z and M coordinates, an empty polygon, a
    /// multipolygon, coordinates out of range, and text past the length or
    /// vertex caps.
    #[test]
    fn area_wkt_refuses_what_the_shared_parser_refuses() {
        // Past the vertex cap inside the length cap: empty pairs count.
        let too_many = format!("POLYGON(({}))", ",".repeat(10_001));
        let too_long = format!("POLYGON((24 60,{}25 61,24 60))", " ".repeat(10_240));
        for bad in [
            "not-coords",
            "1,2,3",
            "POLYGON((24 60, 25 x, 25 61, 24 60))",
            "POLYGON((24 60, 25 60, 25 61, 24 60)",
            "POLYGON((24 60, 25 60))",
            "POLYGON Z((24 60 0, 25 60 0, 25 61 0, 24 60 0))",
            "POLYGON M((24 60 0, 25 60 0, 25 61 0, 24 60 0))",
            "POLYGON ZM((24 60 0 0, 25 60 0 0, 25 61 0 0, 24 60 0 0))",
            "POLYGON((24 60 0, 25 60 0, 25 61 0, 24 60 0))",
            "POLYGON EMPTY",
            "MULTIPOLYGON(((24 60, 25 60, 25 61, 24 60)))",
            "POLYGON((24 60, 25 60, 25 91, 24 60))",
            "POLYGON((24 60, 181 60, 25 61, 24 60))",
            "POLYGON((24 60, 25 NaN, 25 61, 24 60))",
            "0,0,200,10",
            too_many.as_str(),
            too_long.as_str(),
        ] {
            let ours = area_wkt(bad).unwrap_err();
            let shared = parse_area_coords(bad).unwrap_err();
            assert_eq!(ours.to_string(), shared.to_string(), "{bad:.80}");
            assert_eq!(
                ours.class(),
                ds_core::error::ErrorClass::BadRequest,
                "{bad:.80}"
            );
        }
    }

    /// The events statement binds the written polygon, never its text, and
    /// keeps its `LIMIT` one row past the event budget (#1487); a polygon
    /// the parser refuses builds no statement.
    #[test]
    fn events_area_statement_binds_the_parsed_polygon() {
        let engine = engine_with(events_engine_config());
        let built = engine
            .events_area_statement("polygon ((24 60, 25 60, 25 61, 24 61))", None, None)
            .unwrap();
        use crate::query::SqlParam;
        assert_eq!(
            built.params[2],
            SqlParam::Text("POLYGON((24 60,25 60,25 61,24 61,24 60))".into())
        );
        assert!(built.sql.contains("ST_GeomFromText($3, 4326)"));
        assert!(!built.sql.contains("24 60"), "{}", built.sql);
        assert_eq!(built.row_limit(), Some(MAX_AREA_POINT_COVERAGES + 1));
        assert_eq!(
            built.params[3],
            SqlParam::Int(MAX_AREA_POINT_COVERAGES as i64 + 1)
        );
        for bad in [
            "POLYGON((24 60, 25 x, 25 61, 24 60))",
            "POLYGON Z((24 60 0, 25 60 0, 25 61 0, 24 60 0))",
        ] {
            assert!(
                matches!(
                    engine.events_area_statement(bad, None, None),
                    Err(DataServerError::InvalidParameter(_))
                ),
                "{bad}"
            );
        }
    }

    /// Events and stations-only areas refuse a polygon the parser refuses
    /// before reaching the pool: its database is unreachable, so a statement
    /// would fail with an `Engine` error instead of the parser's 400.
    #[test]
    fn sql_areas_refuse_a_bad_polygon_before_any_statement() {
        let mut stations = stations_engine_config(&[]);
        stations.parameters = events_engine_config().parameters;
        stations.parameters[0].source_key = "TEMP".into();
        for config in [events_engine_config(), stations] {
            let engine = engine_with(config);
            engine.schema_state.store(SCHEMA_VALID, Ordering::Release);
            for bad in [
                "POLYGON((24 60, 25 x, 25 61, 24 60))",
                "POLYGON Z((24 60 0, 25 60 0, 25 61 0, 24 60 0))",
                "POLYGON EMPTY",
            ] {
                let err = engine.query_area(bad, None, None, None, None).unwrap_err();
                assert_eq!(
                    err.to_string(),
                    parse_area_coords(bad).unwrap_err().to_string(),
                    "{bad}"
                );
                assert!(matches!(err, DataServerError::InvalidParameter(_)), "{bad}");
            }
        }
    }

    /// #1446: a pick keeps the bare id and every property Features reports,
    /// in order, and adds the event's Features id last, the string
    /// `/items/{featureId}` reads back. An event without a position is not
    /// listed.
    #[test]
    fn a_pick_adds_the_features_id_after_the_features_properties() {
        let time: DateTime<Utc> = "2026-01-01T05:30:00.123456Z".parse().unwrap();
        let record = |position| EventRecord {
            time,
            position,
            id: "17".into(),
            properties: vec![
                ("time".into(), PropertyValue::String(rfc3339(time))),
                ("peak_current".into(), PropertyValue::Float(-12.5)),
            ],
        };
        let feature = record(Some((24.5, 60.25))).into_feature();
        let picked = record(Some((24.5, 60.25)))
            .into_picked()
            .expect("a position");
        assert_eq!(picked.id, "17");
        assert_eq!(feature.id, "17@2026-01-01T05:30:00.123456Z");
        assert_eq!(
            picked.properties,
            vec![
                (
                    "time".to_string(),
                    PropertyValue::String("2026-01-01T05:30:00.123456Z".into())
                ),
                ("peak_current".to_string(), PropertyValue::Float(-12.5)),
                (
                    "feature_id".to_string(),
                    PropertyValue::String(feature.id.clone())
                ),
            ]
        );
        assert_eq!(feature.properties.len(), 2, "Features is unchanged");
        assert!(!feature.properties.contains_key("feature_id"));
        assert_eq!(
            crate::feature::EventKey::parse(&feature.id).map(|k| k.to_string()),
            Some(feature.id.clone())
        );
        assert!(matches!(
            *picked.geometry,
            Geometry::Point { x, y } if (x, y) == (24.5, 60.25)
        ));
        assert!(record(None).into_picked().is_none());
    }

    /// #1100: a pick's region is one polygon of the 13 pixels a strike's
    /// disc reaches the picked pixel from, two across the antimeridian (its
    /// copy a turn back), and a strike's `type` follows the documented cloud
    /// indicator.
    #[test]
    fn pick_footprint_wkt_and_strike_type() {
        let pick = |west: f64, output_crs| FeaturePick {
            parameter: None,
            // 1° pixels, the picked one west..west + 1, 0..1°N.
            map: ds_core::feature_pick::PickMap {
                output_crs,
                wgs84_bbox: [west - 5.0, -5.0, west + 5.0, 5.0],
                width: 10,
                height: 10,
            },
            pixel: (5, 4),
            point: (ds_core::geo::wrap_lon(west + 0.5), 0.5),
            time: None,
            reference_time: None,
            z: None,
            limit: 1,
        };
        let wgs84 = ds_core::map_engine::OutputCrs::Wgs84;
        assert_eq!(
            footprint_wkt(&pick(24.0, &wgs84)),
            "POLYGON((24 3,25 3,25 2,26 2,26 1,27 1,27 0,26 0,26 -1,25 -1,25 -2,\
             24 -2,24 -1,23 -1,23 0,22 0,22 1,23 1,23 2,24 2,24 3))"
        );
        let seam = footprint_wkt(&pick(179.5, &wgs84));
        assert!(
            seam.starts_with("MULTIPOLYGON(((179.5 3,180.5 3,"),
            "{seam}"
        );
        assert!(seam.contains(")),((-180.5 3,-179.5 3,"), "{seam}");
        assert_eq!(
            strike_type(Some(0.0)),
            PropertyValue::String("cloud-to-ground".into())
        );
        assert_eq!(
            strike_type(Some(1.0)),
            PropertyValue::String("intra-cloud".into())
        );
        assert_eq!(strike_type(Some(2.0)), PropertyValue::Float(2.0));
        assert_eq!(strike_type(None), PropertyValue::Null);
    }

    #[test]
    fn resolve_source_keys_expands_none_to_all() {
        use crate::config::ValidatedParameter;
        let cfg = PostgisEngineConfig {
            dsn: "postgres://x/y".into(),
            dsn_was_literal: false,
            pool_size: 4,
            pool_label: None,
            metadata_refresh_secs: 300,
            max_locations: ds_core::config::POSTGIS_DEFAULT_MAX_LOCATIONS,
            location_source: crate::schema::LocationSource::Stations(dummy_stations()),
            observations: dummy_long_obs(),
            parameters: vec![
                ValidatedParameter {
                    name: "t2m".into(),
                    label: "".into(),
                    unit: "°C".into(),
                    observed_property: "air_temperature".into(),
                    source_key: "TEMP".into(),
                    filter: Default::default(),
                },
                ValidatedParameter {
                    name: "ws".into(),
                    label: "".into(),
                    unit: "m/s".into(),
                    observed_property: "wind_speed".into(),
                    source_key: "WIND".into(),
                    filter: Default::default(),
                },
            ],
            locations_window: None,
            events_default_window: None,
            events_extent_bbox: None,
            station_map: Default::default(),
        };
        let keys = resolve_source_keys(&cfg, None).unwrap();
        assert_eq!(keys, vec!["TEMP", "WIND"]);

        let keys = resolve_source_keys(&cfg, Some(&["t2m".into()])).unwrap();
        assert_eq!(keys, vec!["TEMP"]);

        assert!(resolve_source_keys(&cfg, Some(&["unknown".into()])).is_err());

        // The shared EDR rule (#1493): a case variant names the configured
        // parameter (it used to be a 400), in request order, each once, and
        // an unknown name is a 400 listing the configured ones.
        let names = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let keys = resolve_source_keys(&cfg, Some(&names(&["WS", "T2M", "ws"]))).unwrap();
        assert_eq!(keys, ["WIND", "TEMP"]);
        match resolve_source_keys(&cfg, Some(&names(&["t2m", "unknown"]))) {
            Err(DataServerError::InvalidParameter(m)) => {
                assert_eq!(m, "Unknown parameter 'unknown'; available: t2m, ws")
            }
            other => panic!("expected a 400, got {other:?}"),
        }
    }

    /// Build a full engine (lazy pool — no DB I/O until a query needs a
    /// connection) around the given config to exercise the EdrEngine trait
    /// surface. The events rejection paths bail before touching the pool.
    fn engine_with(config: PostgisEngineConfig) -> PostgisEngine {
        let mut registry = crate::pool::PoolRegistry::new();
        let pool = registry
            .get_or_create(
                "postgres://user:pw@127.0.0.1:1/db",
                std::num::NonZeroU32::new(2).unwrap(),
            )
            .expect("lazy pool");
        PostgisEngine::new("test", Arc::new(config), pool)
    }

    fn events_engine_config() -> PostgisEngineConfig {
        use crate::config::ValidatedParameter;
        use crate::schema::{EventsShape, QualifiedTable};
        PostgisEngineConfig {
            dsn: "postgres://user:pw@127.0.0.1:1/db".into(),
            dsn_was_literal: false,
            pool_size: 2,
            pool_label: None,
            metadata_refresh_secs: 300,
            max_locations: ds_core::config::POSTGIS_DEFAULT_MAX_LOCATIONS,
            location_source: crate::schema::LocationSource::None,
            observations: ObservationSchema::Events(EventsShape {
                coverage_bbox: None,
                table: QualifiedTable {
                    schema: "public".into(),
                    table: "lightning".into(),
                },
                time_col: "time".into(),
                time_col_tz: Some("UTC".into()),
                geom_col: "the_geom".into(),
                id_col: "id".into(),
                cloud_indicator_col: None,
                peak_current_col: None,
            }),
            parameters: vec![ValidatedParameter {
                name: "peak_current".into(),
                label: "Peak current".into(),
                unit: "kA".into(),
                observed_property: "peak_current".into(),
                source_key: "peak_current".into(),
                filter: Default::default(),
            }],
            locations_window: None,
            events_default_window: Some(chrono::Duration::hours(1)),
            events_extent_bbox: Some([4.0, 54.0, 42.0, 72.0]),
            station_map: Default::default(),
        }
    }

    #[test]
    fn events_engine_advertises_area_and_radius() {
        let engine = engine_with(events_engine_config());
        assert_eq!(
            engine.supported_query_types(),
            vec!["area".to_string(), "radius".to_string()]
        );
    }

    /// EDR GeoJSON (#929) is offered for station series only: an events
    /// collection answers `Point` coverages with no station to name.
    #[test]
    fn only_station_shapes_serve_station_series() {
        use crate::config::ValidatedParameter;
        let stations = PostgisEngineConfig {
            dsn: "postgres://user:pw@127.0.0.1:1/db".into(),
            dsn_was_literal: false,
            pool_size: 2,
            pool_label: None,
            metadata_refresh_secs: 300,
            max_locations: ds_core::config::POSTGIS_DEFAULT_MAX_LOCATIONS,
            location_source: crate::schema::LocationSource::Stations(dummy_stations()),
            observations: dummy_long_obs(),
            parameters: vec![ValidatedParameter {
                name: "t2m".into(),
                label: "Air temperature".into(),
                unit: "°C".into(),
                observed_property: "air_temperature".into(),
                source_key: "TEMP".into(),
                filter: Default::default(),
            }],
            locations_window: None,
            events_default_window: None,
            events_extent_bbox: None,
            station_map: Default::default(),
        };
        assert!(engine_with(stations).serves_station_series());
        assert!(!engine_with(events_engine_config()).serves_station_series());
    }

    #[test]
    fn events_engine_rejects_station_queries_with_400() {
        let engine = engine_with(events_engine_config());
        let err = engine
            .query_location("some-station", None, None, None, None)
            .unwrap_err();
        assert!(
            matches!(err, DataServerError::InvalidParameter(ref m) if m.contains("area")),
            "got: {err:?}"
        );
        let err = engine
            .query_position("POINT(25 61)", None, None, None, None)
            .unwrap_err();
        assert!(
            matches!(err, DataServerError::InvalidParameter(ref m) if m.contains("area")),
            "got: {err:?}"
        );
    }

    /// #503: an events collection is a Features collection read per request
    /// and paged by cursor, with a time dimension, its configured extent and
    /// no `numberItems`, its time first in a listing. A station shape keeps
    /// its offset-paged inventory served from memory.
    #[test]
    fn events_engine_features_surface() {
        use ds_core::feature_engine::FeatureEngine;
        let events = engine_with(events_engine_config());
        assert!(events.pages_by_cursor());
        assert!(events.reads_on_request());
        assert!(events.has_time_dimension());
        assert_eq!(events.number_items(), None);
        assert_eq!(events.feature_count(), 0);
        assert_eq!(
            FeatureEngine::spatial_extent(&events),
            Some([4.0, 54.0, 42.0, 72.0])
        );
        assert!(events.filterables().is_empty());
        assert!(events.sortables().is_empty());
        assert_eq!(events.summary_properties(), ["time"]);
        assert!(events.items_description().is_some());
        // The window a chain without `datetime` reads, named for the API.
        let now: DateTime<Utc> = "2026-01-01T06:00:00Z".parse().unwrap();
        assert_eq!(
            events.default_datetime(now),
            Some(ds_core::feature::DatetimeInterval {
                start: Some("2026-01-01T05:00:00Z".parse().unwrap()),
                end: Some(now),
            })
        );

        let mut stations = events_engine_config();
        stations.location_source = crate::schema::LocationSource::Stations(dummy_stations());
        stations.observations = dummy_long_obs();
        stations.events_default_window = None;
        stations.events_extent_bbox = None;
        let stations = engine_with(stations);
        assert!(!stations.pages_by_cursor());
        assert!(!stations.reads_on_request());
        assert!(!stations.has_time_dimension());
        assert_eq!(stations.number_items(), Some(0));
        assert_eq!(FeatureEngine::temporal_extent(&stations), None);
        assert!(stations.summary_properties().is_empty());
        assert!(stations.items_description().is_none());
        assert_eq!(stations.default_datetime(now), None);
    }

    /// An events area answer is bounded by its events: a request's statement
    /// reads one row past [`MAX_AREA_POINT_COVERAGES`], a test's past its own
    /// cap, and that row is the 400, whose message names the event budget
    /// and what to narrow.
    #[test]
    fn events_area_statement_reads_one_row_past_the_event_budget() {
        let engine = engine_with(events_engine_config());
        let window = Some((
            "2026-01-01T00:00:00Z".parse().unwrap(),
            "2026-01-02T00:00:00Z".parse().unwrap(),
        ));
        for parameters in [None, Some(vec!["peak_current".to_string()])] {
            let built = engine
                .events_area_statement(
                    "POLYGON((20 60,21 60,21 61,20 61,20 60))",
                    window,
                    parameters.as_deref(),
                )
                .unwrap();
            assert_eq!(built.row_limit(), Some(MAX_AREA_POINT_COVERAGES + 1));
        }
        // A smaller cap, as the database tests pass, reads one row past it.
        let small = engine
            .events_area_statement_within("0,0,1,1", window, None, 100)
            .unwrap();
        assert_eq!(small.row_limit(), Some(101));
        let message = events_budget_exceeded(1, MAX_AREA_POINT_COVERAGES).to_string();
        assert!(
            message.contains(&format!("{MAX_AREA_POINT_COVERAGES}-event budget"))
                && message.contains("narrow the time range or the polygon"),
            "{message}"
        );
        // Where the parameters an event carries make the value budget bind
        // first, the message names that budget, as before.
        let wide = MAX_RESPONSE_VALUES / MAX_AREA_POINT_COVERAGES + 1;
        assert!(events_budget_exceeded(wide, MAX_AREA_POINT_COVERAGES)
            .to_string()
            .contains(&format!(
                "{MAX_RESPONSE_VALUES}-value budget (events × parameters)"
            )));

        // A station collection has no events statement.
        let mut stations = events_engine_config();
        stations.location_source = crate::schema::LocationSource::Stations(dummy_stations());
        stations.observations = dummy_long_obs();
        assert!(engine_with(stations)
            .events_area_statement("0,0,1,1", window, None)
            .is_err());
    }

    /// #503: an id is bound in its column's type only in the form that
    /// type writes, so `017` and `+17` name no `bigint` event and one event
    /// has one id; a type without a bind of its own is compared as text.
    #[test]
    fn event_id_binds_in_its_column_type_only_canonically() {
        use tokio_postgres::types::Type;
        assert_eq!(
            EventIdBind::of(&Type::INT8, "17"),
            Some(Some(EventIdBind::I64(17)))
        );
        assert_eq!(
            EventIdBind::of(&Type::INT4, "-3"),
            Some(Some(EventIdBind::I32(-3)))
        );
        assert_eq!(
            EventIdBind::of(&Type::INT2, "7"),
            Some(Some(EventIdBind::I16(7)))
        );
        for id in ["017", "+17", " 17", "17 ", "1e3", "abc", "", "99999999999"] {
            assert_eq!(EventIdBind::of(&Type::INT4, id), Some(None), "{id:?}");
        }
        assert_eq!(
            EventIdBind::of(&Type::TEXT, "017"),
            Some(Some(EventIdBind::Text("017".into())))
        );
        assert_eq!(EventIdBind::of(&Type::UUID, "017"), None);
        assert_eq!(EventIdBind::of(&Type::NUMERIC, "17"), None);
    }

    /// #1446: a statement the database canceled for its `statement_timeout`
    /// (SQLSTATE 57014) is the deadline every engine answers a read past its
    /// budget with, and a request before the first refresh validated the
    /// tables is "not ready": both 503s that ask for a retry (EDR answers a
    /// deadline 504), never the opaque 500 they were. Any other database
    /// error, and a confirmed schema mismatch, stay the 500. The APIs answer
    /// by class (`api-features/tests/engine_errors_tests.rs`,
    /// `api-edr/tests/openapi_tests.rs`).
    #[test]
    fn statement_timeout_and_pending_validation_are_503s() {
        use ds_core::error::ErrorClass;
        use ds_core::feature::FeatureQuery;
        use ds_core::feature_engine::FeatureEngine;
        use tokio_postgres::error::SqlState;

        let timeout = pg_error(Some(&SqlState::QUERY_CANCELED));
        assert!(matches!(timeout, DataServerError::DeadlineExceeded));
        assert_eq!(timeout.class(), ErrorClass::DeadlineExceeded);
        assert_eq!(timeout.class().status_code(), 503);
        assert!(timeout.class().is_transient());
        for code in [
            Some(&SqlState::UNDEFINED_COLUMN),
            Some(&SqlState::INSUFFICIENT_PRIVILEGE),
            None,
        ] {
            let error = pg_error(code);
            assert!(
                matches!(error, DataServerError::Engine(ref m) if m == "database query failed"),
                "{code:?}: {error:?}"
            );
            assert_eq!(error.class(), ErrorClass::Internal);
        }

        // This pool reaches no database: every answer below comes before one.
        let not_ready = |error: DataServerError| {
            assert!(
                matches!(error, DataServerError::ResourceExhausted),
                "{error:?}"
            );
            assert_eq!(error.class(), ErrorClass::Busy);
            assert_eq!(error.class().status_code(), 503);
        };
        let events = engine_with(events_engine_config());
        let polygon = "POLYGON((20 60,21 60,21 61,20 61,20 60))";
        let (start, end): (DateTime<Utc>, DateTime<Utc>) = (
            "2026-01-01T05:00:00Z".parse().unwrap(),
            "2026-01-01T06:00:00Z".parse().unwrap(),
        );
        let window = Some((start, end));
        not_ready(
            events
                .query_area(polygon, window, None, None, None)
                .unwrap_err(),
        );
        not_ready(events.get_features(&FeatureQuery::default()).unwrap_err());
        not_ready(
            ds_core::events::EventSource::recent_events(&events, start, end, 10).unwrap_err(),
        );
        let mut stations = events_engine_config();
        stations.location_source = crate::schema::LocationSource::Stations(dummy_stations());
        stations.observations = dummy_long_obs();
        let stations = engine_with(stations);
        not_ready(
            stations
                .query_location("a", window, None, None, None)
                .unwrap_err(),
        );
        not_ready(
            stations
                .query_area(polygon, window, None, None, None)
                .unwrap_err(),
        );

        // A confirmed mismatch is a configuration to fix, not a retry.
        stations
            .schema_state
            .store(SCHEMA_INVALID, Ordering::Release);
        let invalid = stations
            .query_location("a", window, None, None, None)
            .unwrap_err();
        assert_eq!(invalid.class(), ErrorClass::Internal, "{invalid:?}");
    }

    /// #503: what the events Features surface turns down before it reads: a
    /// cursor it did not write, an offset, a sort or a filter are 400s, an
    /// id that is no event key a 404. Then, before the schema is validated,
    /// a well-formed request is the pending 503; this pool reaches no
    /// database, so none of these touched one.
    #[test]
    fn events_features_reject_before_reading() {
        use ds_core::feature::{FeatureQuery, SortKey};
        use ds_core::feature_engine::FeatureEngine;
        let engine = engine_with(events_engine_config());
        let rejected = [
            FeatureQuery {
                cursor: Some("nope".into()),
                ..Default::default()
            },
            FeatureQuery {
                cursor: Some("17@yesterday".into()),
                ..Default::default()
            },
            // No text bind holds a NUL; the database would answer a 500.
            FeatureQuery {
                cursor: Some("\0@2026-01-01T00:00:00Z".into()),
                ..Default::default()
            },
            // Not the cursor this engine writes for that key.
            FeatureQuery {
                cursor: Some("17@2026-01-01T07:30:00+02:00".into()),
                ..Default::default()
            },
            FeatureQuery {
                offset: 100,
                ..Default::default()
            },
            FeatureQuery {
                sortby: vec![SortKey::ascending("time")],
                ..Default::default()
            },
            FeatureQuery {
                property_filters: vec![("type".into(), "x".into())],
                ..Default::default()
            },
        ];
        for query in &rejected {
            let err = engine.get_features(query).unwrap_err();
            assert!(
                matches!(err, DataServerError::InvalidParameter(_)),
                "{query:?}: {err:?}"
            );
        }
        for id in [
            "17",
            "\0@2026-01-01T00:00:00Z",
            "17@2026-01-01T07:30:00+02:00",
            "17@2026-01-01T05:30:00.000Z",
        ] {
            let err = FeatureEngine::get_feature(&engine, id).unwrap_err();
            assert!(
                matches!(err, DataServerError::FeatureNotFound(_)),
                "{id:?}: {err:?}"
            );
        }

        let pending = |err: DataServerError| matches!(err, DataServerError::ResourceExhausted);
        assert!(pending(
            engine.get_features(&FeatureQuery::default()).unwrap_err()
        ));
        assert!(pending(
            engine
                .get_features(&FeatureQuery {
                    cursor: Some("17@2026-01-01T05:30:00Z".into()),
                    ..Default::default()
                })
                .unwrap_err()
        ));
        assert!(pending(
            FeatureEngine::get_feature(&engine, "17@2026-01-01T05:30:00Z").unwrap_err()
        ));
    }

    #[test]
    fn assemble_event_coverages_one_point_per_event() {
        use crate::config::ValidatedParameter;
        use crate::schema::{EventsShape, QualifiedTable};
        let cfg = PostgisEngineConfig {
            dsn: "postgres://x/y".into(),
            dsn_was_literal: false,
            pool_size: 4,
            pool_label: None,
            metadata_refresh_secs: 300,
            max_locations: ds_core::config::POSTGIS_DEFAULT_MAX_LOCATIONS,
            location_source: crate::schema::LocationSource::None,
            observations: ObservationSchema::Events(EventsShape {
                coverage_bbox: None,
                table: QualifiedTable {
                    schema: "public".into(),
                    table: "lightning".into(),
                },
                time_col: "time".into(),
                time_col_tz: Some("UTC".into()),
                geom_col: "the_geom".into(),
                id_col: "id".into(),
                cloud_indicator_col: None,
                peak_current_col: None,
            }),
            parameters: vec![ValidatedParameter {
                name: "peak_current".into(),
                label: "Peak current".into(),
                unit: "kA".into(),
                observed_property: "peak_current".into(),
                source_key: "peak_current".into(),
                filter: Default::default(),
            }],
            locations_window: None,
            events_default_window: Some(chrono::Duration::hours(1)),
            events_extent_bbox: None,
            station_map: Default::default(),
        };
        let t0: DateTime<Utc> = "2026-07-11T17:00:00Z".parse().unwrap();
        let t1: DateTime<Utc> = "2026-07-11T17:05:00Z".parse().unwrap();
        let events = vec![
            EventRow {
                time: t0,
                lon: 25.0,
                lat: 61.0,
                values: vec![Some(-12.5)],
            },
            EventRow {
                time: t1,
                lon: 26.0,
                lat: 62.0,
                values: vec![None],
            },
        ];

        let out = assemble_event_coverages(&cfg, &["peak_current"], events);
        assert_eq!(out.len(), 2);

        match &out[0].domain {
            DomainDescription::Point { x, y, t, z } => {
                assert_eq!(*x, 25.0);
                assert_eq!(*y, 61.0);
                assert_eq!(*t, Some(t0));
                assert!(z.is_none());
            }
            other => panic!("expected Point domain, got {other:?}"),
        }
        // 0-d scalar ranges: empty shape/axis_names, exactly one value —
        // the CoverageJSON scalar NdArray form the API layer emits.
        let nd = &out[0].ranges["peak_current"];
        assert!(nd.shape.is_empty());
        assert!(nd.axis_names.is_empty());
        assert_eq!(nd.values, vec![Some(-12.5)]);
        assert_eq!(out[0].parameters["peak_current"].unit, "kA");
        // A null measurement stays null, not zero.
        assert_eq!(out[1].ranges["peak_current"].values, vec![None]);
    }

    fn meta_with(locations: Vec<Location>) -> CollectionMeta {
        let stations: Vec<crate::metadata::FeatureStation> = locations
            .iter()
            .map(|l| crate::metadata::FeatureStation {
                id: l.id.clone(),
                label: l.label.clone(),
                lat: l.latitude,
                lon: l.longitude,
                properties: std::sync::Arc::new(HashMap::new()),
            })
            .collect();
        let station_idx: HashMap<String, usize> = locations
            .iter()
            .enumerate()
            .map(|(i, l)| (l.id.clone(), i))
            .collect();
        CollectionMeta {
            filterables: ds_core::feature::property_names(
                stations
                    .iter()
                    .map(|s: &crate::metadata::FeatureStation| s.properties.as_ref()),
            ),
            feature_stations: std::sync::Arc::new(stations),
            locations: std::sync::Arc::new(LocationSnapshot::new(locations)),
            station_idx: std::sync::Arc::new(station_idx),
            parameters: std::sync::Arc::default(),
            temporal_extent: None,
            future_latest: None,
            spatial_extent: None,
            wms_times: std::sync::Arc::new(Vec::new()),
            raster_info: std::sync::Arc::new(crate::maps::build_raster_info(
                &stations_engine_config(&[]),
                None,
                &[],
            )),
            locations_cut: None,
            version: 1,
        }
    }

    fn loc(id: &str, lon: f64, lat: f64) -> Location {
        Location {
            id: id.into(),
            label: id.into(),
            latitude: lat,
            longitude: lon,
        }
    }

    /// #671: the observations-derived area path is an exact polygon test,
    /// not the polygon's bbox — and a station exactly on the edge is in.
    #[test]
    fn stations_in_polygon_is_exact_and_boundary_inclusive() {
        let stations = vec![
            loc("inside", 10.5, 50.5),
            loc("bbox-only", 11.9, 51.9), // inside the bbox, outside the triangle
            loc("north-edge", 10.0, 52.0),
            loc("east-edge", 12.0, 50.0),
            loc("outside", 13.0, 53.0),
        ];
        let tri = parse_area_coords("POLYGON((10 50, 12 50, 10 52, 10 50))").unwrap();
        let found = stations_in_polygon(&stations, &tri);
        let ids: Vec<&str> = found.iter().map(|l| l.id.as_str()).collect();
        assert_eq!(ids, vec!["inside", "north-edge", "east-edge"]);
        let rect = parse_area_coords("10,50,12,52").unwrap();
        assert_eq!(stations_in_polygon(&stations, &rect).len(), 4);
    }

    #[test]
    fn station_cap_maps_to_query_too_large_not_engine_error() {
        // #1501: the cap is the coverage cap, 100 000 stations, still far
        // above the old 10 000 ceiling a 20 000-station network used to hit
        // (#1062).
        assert_eq!(MAX_AREA_POINT_COVERAGES, 100_000);
        assert!(check_station_count(20_000).is_ok());
        // Exactly the cap is answered.
        assert!(check_station_count(MAX_AREA_POINT_COVERAGES).is_ok());

        // A full prefilter batch, one past the cap, is QueryTooLarge (HTTP
        // 400 with the message naming the cap), never Engine (opaque HTTP
        // 500).
        match check_station_count(MAX_STATIONS_IN_POLYGON).unwrap_err() {
            DataServerError::QueryTooLarge(msg) => {
                assert!(msg.contains("100000 stations"), "message: {msg}");
                assert!(msg.contains("narrow the polygon"), "message: {msg}");
            }
            other => panic!("expected QueryTooLarge, got: {other:?}"),
        }
    }

    /// #1501: the observations-derived prefilter stops one past the coverage
    /// cap, however many cached stations the polygon holds.
    #[test]
    fn stations_in_polygon_takes_one_past_the_coverage_cap() {
        let held = MAX_AREA_POINT_COVERAGES + 10;
        let stations: Vec<Location> = (0..held)
            .map(|n| {
                loc(
                    &n.to_string(),
                    (n % 1000) as f64 * 0.001,
                    (n / 1000) as f64 * 0.001,
                )
            })
            .collect();
        let all = parse_area_coords("-1,-1,2,2").unwrap();
        let found = stations_in_polygon(&stations, &all);
        assert_eq!(found.len(), MAX_STATIONS_IN_POLYGON);
        assert_eq!(found.last().map(|l| l.id.as_str()), Some("100000"));
        assert!(check_station_count(found.len()).is_err());
        // Rows 0..=99 of the grid: exactly the cap, answered.
        let at_cap = parse_area_coords("-0.0005,-0.0005,1,0.0995").unwrap();
        let found = stations_in_polygon(&stations, &at_cap);
        assert_eq!(found.len(), MAX_AREA_POINT_COVERAGES);
        assert!(check_station_count(found.len()).is_ok());
    }

    /// #1062: a stations view without a unique id lists a station twice.
    /// The area paths read it once, at its first place, so the fan-out
    /// cannot answer it twice where the set-based path answers it once.
    #[test]
    fn area_stations_hold_each_id_once_at_its_first_place() {
        let stations = vec![
            loc("b", 1.0, 1.0),
            loc("a", 2.0, 2.0),
            loc("b", 3.0, 3.0),
            loc("c", 4.0, 4.0),
            loc("a", 5.0, 5.0),
        ];
        let kept: Vec<(String, f64)> = distinct_stations(stations)
            .into_iter()
            .map(|l| (l.id, l.longitude))
            .collect();
        assert_eq!(
            kept,
            vec![("b".into(), 1.0), ("a".into(), 2.0), ("c".into(), 4.0)]
        );

        // Without a repeat the list is untouched.
        let unique = vec![loc("x", 1.0, 1.0), loc("y", 2.0, 2.0)];
        let ids: Vec<String> = distinct_stations(unique)
            .into_iter()
            .map(|l| l.id)
            .collect();
        assert_eq!(ids, vec!["x", "y"]);
    }

    fn at(s: &str) -> DateTime<Utc> {
        s.parse().unwrap()
    }

    /// #1062: an instant or a short window runs set-based whatever the
    /// station count; a long window keeps the fan-out while it can run it.
    #[test]
    fn short_windows_run_set_based() {
        let t0 = at("2026-01-01T06:00:00Z");
        let instant = Some((t0, t0));
        let hour = Some((t0, t0 + SET_BASED_MAX_WINDOW));
        let week = Some((t0, t0 + chrono::Duration::days(7)));
        for stations in [1, 50, 20_000, 30_000] {
            for per_station in [1, 2, 8] {
                assert_eq!(
                    area_path(instant, stations, per_station),
                    AreaPath::SetBased
                );
                assert_eq!(area_path(hour, stations, per_station), AreaPath::SetBased);
            }
        }
        // Just past the threshold, the fan-out takes what it can run.
        let longer = Some((t0, t0 + SET_BASED_MAX_WINDOW + chrono::Duration::seconds(1)));
        assert_eq!(area_path(longer, 100, 1), AreaPath::FanOut);
        assert_eq!(area_path(week, 8_000, 2), AreaPath::FanOut);
        assert_eq!(area_path(week, MAX_AREA_QUERIES, 1), AreaPath::FanOut);
    }

    /// #1062: a long window the fan-out cannot run goes set-based, so the
    /// value budget decides; without `datetime` the fan-out keeps its
    /// statement cap.
    #[test]
    fn long_windows_past_the_fan_out_cap_run_set_based() {
        let t0 = at("2026-01-01T06:00:00Z");
        let week = Some((t0, t0 + chrono::Duration::days(7)));
        assert_eq!(area_path(week, MAX_AREA_QUERIES + 1, 1), AreaPath::SetBased);
        assert_eq!(area_path(week, 20_000, 2), AreaPath::SetBased);
        assert_eq!(area_path(week, 2_501, 8), AreaPath::SetBased);
        assert_eq!(area_path(None, 1, 1), AreaPath::FanOut);
        assert_eq!(area_path(None, 30_000, 8), AreaPath::FanOut);
    }

    #[test]
    fn area_query_count_scales_stations_against_parameters() {
        // The parameter count multiplies into the bound: many stations ×
        // few parameters passes, the same stations × many parameters does
        // not — matching "number of parameters is a factor".
        assert!(enforce_area_query_count(8_276, 1).is_ok());
        assert!(enforce_area_query_count(8_276, 2).is_ok());
        match enforce_area_query_count(8_276, 6).unwrap_err() {
            DataServerError::QueryTooLarge(msg) => {
                assert!(msg.contains("49656"), "message should show the math: {msg}");
                assert!(msg.contains("parameter list"), "message: {msg}");
            }
            other => panic!("expected QueryTooLarge, got: {other:?}"),
        }
        // Exact boundary: MAX_AREA_QUERIES itself passes, +1 fails.
        assert!(enforce_area_query_count(MAX_AREA_QUERIES, 1).is_ok());
        assert!(enforce_area_query_count(MAX_AREA_QUERIES + 1, 1).is_err());
        // Overflow-safe.
        assert!(enforce_area_query_count(usize::MAX, 2).is_err());
    }

    #[test]
    fn budget_exceeded_is_query_too_large_with_actionable_message() {
        match budget_exceeded() {
            DataServerError::QueryTooLarge(msg) => {
                assert!(msg.contains("narrow the time range"), "message: {msg}");
            }
            other => panic!("expected QueryTooLarge, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn feature_property_filters_use_cached_properties_before_paging() {
        use ds_core::feature::{FeatureQuery, PropertyValue};
        use ds_core::feature_engine::FeatureEngine;
        // A station shape: since #503 an events collection's features are
        // its events, read from the table, not the cached stations.
        let engine = engine_with(stations_engine_config(&["region"]));
        let mut meta = meta_with(vec![
            loc("a", 10.0, 60.0),
            loc("b", 20.0, 60.0),
            loc("c", 30.0, 60.0),
        ]);
        for station in Arc::make_mut(&mut meta.feature_stations) {
            station.properties = Arc::new(HashMap::from([(
                "region".into(),
                PropertyValue::String(if station.id == "a" { "west" } else { "east" }.into()),
            )]));
        }
        meta.filterables = ds_core::feature::property_names(
            meta.feature_stations.iter().map(|s| s.properties.as_ref()),
        );
        engine.cache().store(meta);
        assert!(engine.filterables().contains("region"));
        let query = FeatureQuery {
            property_filters: vec![("region".into(), "east".into())],
            limit: 1,
            offset: 1,
            ..Default::default()
        };
        let page = engine.get_features(&query).unwrap();
        assert_eq!(page.number_matched, Some(2));
        assert_eq!(page.features[0].id, "c");
        assert_eq!(page.next_offset, None);
    }

    /// A stations-only engine whose stations table maps `property_cols`.
    fn stations_engine_config(property_cols: &[&str]) -> PostgisEngineConfig {
        PostgisEngineConfig {
            dsn: "postgres://user:pw@127.0.0.1:1/db".into(),
            dsn_was_literal: false,
            pool_size: 2,
            pool_label: None,
            metadata_refresh_secs: 300,
            max_locations: ds_core::config::POSTGIS_DEFAULT_MAX_LOCATIONS,
            location_source: crate::schema::LocationSource::Stations(
                crate::schema::StationsMapping {
                    property_cols: property_cols.iter().map(|c| (*c).to_string()).collect(),
                    ..dummy_stations()
                },
            ),
            observations: dummy_long_obs(),
            parameters: vec![],
            locations_window: None,
            events_default_window: None,
            events_extent_bbox: None,
            station_map: Default::default(),
        }
    }

    /// What the Features API needs for `?territory=FI` to answer 200 with
    /// zero features: the name is filterable and the engine pages an empty
    /// match set without error.
    fn assert_territory_filter_matches_nothing(engine: &PostgisEngine) {
        use ds_core::feature::FeatureQuery;
        use ds_core::feature_engine::FeatureEngine;
        assert!(
            engine.filterables().contains("territory"),
            "filterables: {:?}",
            engine.filterables()
        );
        let query = FeatureQuery {
            property_filters: vec![("territory".into(), "FI".into())],
            ..Default::default()
        };
        let page = engine.get_features(&query).unwrap();
        assert_eq!(page.number_matched, Some(0));
        assert_eq!(page.number_returned, 0);
        assert!(page.features.is_empty());
    }

    /// #1024: a configured station property is a valid filter before the
    /// first metadata refresh and after one that failed because the database
    /// was unreachable at boot, not a 400 until the first row arrives.
    #[tokio::test]
    async fn configured_property_filter_survives_a_failed_first_refresh() {
        let engine = engine_with(stations_engine_config(&["territory"]));
        assert_territory_filter_matches_nothing(&engine);

        // Nothing listens on port 1: the refresh fails and the seeded
        // snapshot stays in place.
        let refreshed =
            tokio::time::timeout(Duration::from_secs(30), engine.refresh_metadata()).await;
        assert!(
            matches!(refreshed, Ok(Err(_))),
            "a refresh against port 1 must fail, not succeed or hang"
        );
        assert_eq!(engine.health_snapshot().refresh_failures, 1);
        assert_eq!(engine.cache().load().version, 0);
        assert_territory_filter_matches_nothing(&engine);
    }

    /// #1024: a refresh that reads an empty stations table keeps the
    /// configured property columns filterable.
    #[test]
    fn configured_property_filter_is_valid_on_an_empty_stations_table() {
        let engine = engine_with(stations_engine_config(&["territory"]));
        let refreshed = CollectionMeta::build(
            engine.config(),
            crate::metadata::LocationSet::default(),
            crate::metadata::TemporalRead::default(),
            1,
        );
        engine.cache().store(refreshed);
        assert_eq!(engine.cache().load().version, 1);
        assert_territory_filter_matches_nothing(&engine);
    }

    /// The EDR descriptions of `t2m` (labelled) and `ws` (no label, so the
    /// name stands in), as configured, from the metadata snapshot: two
    /// reads share one `Arc` (#1500).
    fn assert_configured_parameters_described(engine: &PostgisEngine) {
        let params = engine.get_parameter_descriptions();
        assert!(Arc::ptr_eq(&params, &engine.get_parameter_descriptions()));
        assert_eq!(params.len(), 2, "descriptions: {params:?}");
        let t2m = &params["t2m"];
        assert_eq!(t2m.label, "Air temperature");
        assert_eq!(t2m.unit, "°C");
        assert_eq!(t2m.observed_property, "air_temperature");
        let ws = &params["ws"];
        assert_eq!(ws.label, "ws");
        assert_eq!(ws.unit, "m/s");
        assert_eq!(ws.observed_property, "wind_speed");
    }

    /// #1072: the parameter descriptions come from config alone, so they are
    /// served before the first metadata refresh and after one that failed
    /// because the database was unreachable at boot.
    #[tokio::test]
    async fn configured_parameters_are_described_before_any_refresh() {
        use crate::config::ValidatedParameter;
        let engine = engine_with(PostgisEngineConfig {
            parameters: vec![
                ValidatedParameter {
                    name: "t2m".into(),
                    label: "Air temperature".into(),
                    unit: "°C".into(),
                    observed_property: "air_temperature".into(),
                    source_key: "TEMP".into(),
                    filter: Default::default(),
                },
                ValidatedParameter {
                    name: "ws".into(),
                    label: "".into(),
                    unit: "m/s".into(),
                    observed_property: "wind_speed".into(),
                    source_key: "WIND".into(),
                    filter: Default::default(),
                },
            ],
            ..stations_engine_config(&[])
        });
        assert_configured_parameters_described(&engine);

        // Nothing listens on port 1: the refresh fails and the seeded
        // snapshot stays in place.
        let refreshed =
            tokio::time::timeout(Duration::from_secs(30), engine.refresh_metadata()).await;
        assert!(
            matches!(refreshed, Ok(Err(_))),
            "a refresh against port 1 must fail, not succeed or hang"
        );
        assert_eq!(engine.cache().load().version, 0);
        assert_configured_parameters_described(&engine);
    }

    /// #1072: the events shape's spatial extent is its configured
    /// `extent_bbox`, never read from the database, so it too is served
    /// before the first refresh.
    #[test]
    fn events_extent_is_served_before_any_refresh() {
        let engine = engine_with(events_engine_config());
        assert_eq!(engine.cache().load().version, 0);
        assert_eq!(engine.get_spatial_extent(), Some([4.0, 54.0, 42.0, 72.0]));
        assert_eq!(
            engine.get_parameter_descriptions()["peak_current"].unit,
            "kA"
        );
    }

    /// #1063: a station collection's map surface — a layer per parameter on
    /// one time axis, a content version that is never `0`, layers
    /// GetFeatureInfo does not read — while the events layer keeps its own.
    #[test]
    fn station_shapes_serve_a_symbol_layer_per_parameter() {
        use ds_core::map_engine::MapEngine;
        let engine = engine_with(crate::station_map::tests::station_config());
        let info = engine.raster_info_shared();
        assert_eq!(info.parameter, "t2m");
        assert_eq!(info.unit, "°C");
        let layers: Vec<(&str, &str, &str)> = info
            .parameters
            .iter()
            .map(|p| (p.name.as_str(), p.title.as_str(), p.unit.as_str()))
            .collect();
        assert_eq!(
            layers,
            vec![("t2m", "Air temperature", "°C"), ("rh", "Humidity", "%")]
        );
        assert!(!engine.layer_shows_values("t2m"));
        assert_ne!(engine.content_version(), 0);

        let events = engine_with(events_engine_config());
        let info = events.raster_info();
        assert_eq!(info.parameter, crate::maps::LIGHTNING_AGE_PARAMETER);
        assert!(info.parameters.is_empty());
        assert_eq!(info.spatial_extent, Some([4.0, 54.0, 42.0, 72.0]));
        assert_eq!(events.content_version(), 0);
        assert!(events.layer_shows_values(crate::maps::LIGHTNING_AGE_PARAMETER));
    }

    /// #1421: an events frame keeps version `0`, which lets the API layers
    /// pin an exact `TIME` `immutable`, only once it is settled: its window
    /// ends an hour or more before the newest strike the snapshot holds. The
    /// table's writer can insert strikes late and out of order, so a frame
    /// within that hour, at the newest step, past the newest strike or in the
    /// future keeps a nonzero version and is sent short. With no strikes
    /// yet, nothing is settled. A settled frame's version never moves again,
    /// so its cached renders stay put.
    #[test]
    fn only_a_settled_events_frame_keeps_version_zero() {
        use ds_core::map_engine::MapEngine;
        let at = |s: &str| -> DateTime<Utc> { s.parse().unwrap() };
        let cfg = events_engine_config();
        let engine = engine_with(cfg.clone());
        // The version the API layers key a request for `time` on.
        let version = |time: &str| {
            let end = engine.resolve_parameter_time(None, Some(at(time)), None);
            engine.content_version_for(None, end, None, None)
        };
        assert_ne!(version("2026-07-10T00:00:00Z"), 0, "no strikes yet");

        let newest = at("2026-07-11T20:20:37Z");
        engine.cache().store(CollectionMeta::build(
            &cfg,
            crate::metadata::LocationSet::default(),
            crate::metadata::TemporalRead {
                extent: Some((newest - chrono::Duration::days(3), newest)),
                future_latest: None,
            },
            1,
        ));
        for (time, settled) in [
            // Older than the advertised axis, on it, an hour before the
            // newest strike, and one floored there.
            ("2026-07-10T00:00:00Z", true),
            ("2026-07-11T18:00:00Z", true),
            ("2026-07-11T19:20:00Z", true),
            ("2026-07-11T19:20:59Z", true),
            // Within the hour, the newest step, past the newest strike.
            ("2026-07-11T19:21:00Z", false),
            ("2026-07-11T20:20:00Z", false),
            ("2026-07-11T20:21:00Z", false),
            ("2026-07-12T06:00:00Z", false),
        ] {
            assert_eq!(version(time) == 0, settled, "{time}");
        }
        // Without TIME: the newest step, never settled.
        assert_ne!(
            engine.content_version_for(None, engine.resolve_time(None, None), None, None),
            0
        );
    }

    /// #1432: an unsettled events frame's version, and the strike window it
    /// is read under, move with the newest strike the snapshot holds, so a
    /// refresh that brings a newer strike reads the frame again instead of
    /// drawing its first read until it settles. A refresh that found
    /// nothing new keeps both. Settling changes the key to version `0`,
    /// which no read made before the frame settled holds, and a settled
    /// frame keeps that key over every later refresh, so the long tail's
    /// windows and renders are never orphaned. `content_version_for` and
    /// the window key report the same version.
    #[test]
    fn an_unsettled_events_frame_follows_the_newest_strike() {
        use crate::maps::window_key;
        use ds_core::map_engine::MapEngine;
        let at = |s: &str| -> DateTime<Utc> { s.parse().unwrap() };
        let cfg = events_engine_config();
        let shape = cfg.events().expect("events shape").clone();
        let engine = engine_with(cfg.clone());
        let refresh = |newest: &str, version: u64| {
            engine.cache().store(CollectionMeta::build(
                &cfg,
                crate::metadata::LocationSet::default(),
                crate::metadata::TemporalRead {
                    extent: Some((at(newest) - chrono::Duration::days(3), at(newest))),
                    future_latest: None,
                },
                version,
            ));
        };
        // The frame at 20:00, asked for as 20:00:30; one an hour and a half
        // older; one past the newest strike.
        let frame = at("2026-07-11T20:00:00Z");
        let older = at("2026-07-11T18:30:00Z");
        let future = at("2026-07-12T06:00:00Z");
        // The version the API layers key the frame on, and the strike
        // window `get_raster_tile` reads, which carries the same version.
        let keyed = |end: DateTime<Utc>| {
            let resolved = engine.resolve_parameter_time(None, Some(end), None);
            let version = engine.content_version_for(None, resolved, None, None);
            let key = window_key(&engine, &shape, &engine.cache().load(), end);
            assert_eq!(key.3, version, "the window key and the frame agree");
            assert_eq!(key.2 - key.1, chrono::Duration::hours(1), "the window");
            (version, key)
        };
        assert_eq!(
            engine.resolve_parameter_time(None, Some(at("2026-07-11T20:00:30Z")), None),
            Some(frame)
        );

        // No strike yet: nothing settled, one version.
        let (empty, _) = keyed(frame);
        assert_ne!(empty, 0);

        // 20:20:37: the frame is unsettled.
        refresh("2026-07-11T20:20:37Z", 1);
        let (first, first_key) = keyed(frame);
        let (older_version, older_key) = keyed(older);
        let (future_first, _) = keyed(future);
        assert_ne!(first, 0);
        assert_ne!(first, empty, "the first strike moves it");
        assert_ne!(future_first, 0);
        assert_eq!(older_version, 0, "settled");

        // A refresh that found nothing new keeps the version and the key.
        refresh("2026-07-11T20:20:37Z", 2);
        assert_eq!(keyed(frame), (first, first_key.clone()));

        // A newer strike, 20:40: still unsettled, read again.
        refresh("2026-07-11T20:40:00Z", 3);
        let (second, second_key) = keyed(frame);
        let (future_second, _) = keyed(future);
        assert_ne!(second, 0);
        assert_ne!(second, first, "a newer strike moves the version");
        assert_ne!(second_key, first_key, "and the window is read again");
        assert_ne!(future_second, future_first, "a future frame too");

        // 21:00, an hour after the frame: settled, a key no earlier read has.
        refresh("2026-07-11T21:00:00Z", 4);
        let (settled, settled_key) = keyed(frame);
        assert_eq!(settled, 0);
        assert_ne!(settled_key, first_key);
        assert_ne!(settled_key, second_key);

        // Later strikes move neither a settled frame nor an older one.
        refresh("2026-07-12T02:00:00Z", 5);
        assert_eq!(keyed(frame), (0, settled_key));
        assert_eq!(keyed(older), (0, older_key));
    }

    /// #1063, #507: a station layer renders the instant `resolve_time` and
    /// `resolve_parameter_time` key the caches on — the latest advertised
    /// step without `TIME`, the `[postgis.map] time_step` an explicit one
    /// falls in — and a frame with no cached station needs no database.
    #[test]
    fn station_layers_render_the_instant_they_resolve() {
        use ds_core::map_engine::{MapEngine, OutputCrs};
        let at = |s: &str| -> DateTime<Utc> { s.parse().unwrap() };
        let latest = at("2026-10-18T06:08:40Z");
        let explicit = at("2026-10-18T05:42:59Z");
        let engine_stepping = |minutes: i64| {
            let mut cfg = crate::station_map::tests::station_config();
            cfg.station_map.time_step = chrono::Duration::minutes(minutes);
            let engine = engine_with(cfg.clone());
            engine.cache().store(CollectionMeta::build(
                &cfg,
                crate::metadata::LocationSet::default(),
                crate::metadata::TemporalRead {
                    extent: Some((latest - chrono::Duration::hours(2), latest)),
                    future_latest: None,
                },
                1,
            ));
            engine
        };
        // A configured 15-minute step.
        let quarter = engine_stepping(15);
        assert_eq!(
            quarter.resolve_time(None, None),
            Some(at("2026-10-18T06:00:00Z"))
        );
        assert_eq!(
            quarter.resolve_parameter_time(Some("t2m"), Some(explicit), None),
            Some(at("2026-10-18T05:30:00Z"))
        );
        let times = quarter.raster_info().times;
        assert!(times
            .windows(2)
            .all(|w| w[1] - w[0] == chrono::Duration::minutes(15)));

        // The default 10-minute step, rendered.
        let engine = engine_stepping(10);
        let step = at("2026-10-18T06:00:00Z");
        assert_eq!(engine.resolve_time(None, None), Some(step));
        assert_eq!(
            engine.resolve_parameter_time(Some("rh"), Some(explicit), None),
            Some(at("2026-10-18T05:40:00Z"))
        );
        assert_eq!(engine.raster_info().times.last(), Some(&step));

        let render = |parameter: Option<&str>| {
            engine.get_raster_tile(
                [0.0, 0.0, 10.0, 10.0],
                8,
                8,
                Some(explicit),
                &OutputCrs::Wgs84,
                parameter,
                None,
                None,
            )
        };
        // Pending validation blocks the database path, as for EDR.
        assert!(render(Some("rh")).is_err());
        engine.schema_state.store(SCHEMA_VALID, Ordering::Release);
        assert!(render(Some("rh")).unwrap().is_empty());
        assert!(render(None).unwrap().is_empty());
        assert!(matches!(
            render(Some("nope")),
            Err(DataServerError::InvalidParameter(_))
        ));
    }

    /// #586: `/metrics` can be public, so the default pool label names no
    /// user, host or database; a configured one is served as written.
    #[test]
    fn the_default_pool_label_names_nothing_of_the_dsn() {
        let mut cfg = crate::station_map::tests::station_config();
        cfg.dsn = "postgres://alice:s3cret@db.example.com:5433/obs".into();
        let label = engine_with(cfg.clone()).pool_key_label().to_string();
        assert_eq!(label.len(), 12, "{label}");
        assert!(label.bytes().all(|b| b.is_ascii_hexdigit()), "{label}");

        cfg.pool_label = Some("observations".into());
        assert_eq!(engine_with(cfg).pool_key_label(), "observations");
    }

    // ---- map-layer cache fills end with the render that started them ------

    /// The frame both map-layer fill tests draw: on the station layers'
    /// 10-minute step and the events layer's minute.
    fn map_fill_end() -> DateTime<Utc> {
        "2026-07-11T20:00:00Z".parse().unwrap()
    }

    /// A station engine whose snapshot holds two stations and whose tables
    /// are validated, on a fan-out limiter of its own (`label`).
    fn map_fill_station_engine(label: &str) -> Arc<PostgisEngine> {
        let mut cfg = crate::station_map::tests::station_config();
        cfg.pool_label = Some(label.into());
        let engine = engine_with(cfg);
        let set = crate::metadata::LocationSet::of_station_rows(
            engine.config(),
            vec![station("a"), station("b")],
        );
        engine.cache().store(CollectionMeta::build(
            engine.config(),
            set,
            crate::metadata::TemporalRead::default(),
            1,
        ));
        engine.schema_state.store(SCHEMA_VALID, Ordering::Release);
        Arc::new(engine)
    }

    /// An events engine with strikes up to half an hour after
    /// [`map_fill_end`], validated, on a fan-out limiter of its own.
    fn map_fill_events_engine(label: &str) -> Arc<PostgisEngine> {
        let mut cfg = events_engine_config();
        cfg.pool_label = Some(label.into());
        let engine = engine_with(cfg);
        let end = map_fill_end();
        engine.cache().store(CollectionMeta::build(
            engine.config(),
            crate::metadata::LocationSet::default(),
            crate::metadata::TemporalRead {
                extent: Some((
                    end - chrono::Duration::days(3),
                    end + chrono::Duration::minutes(30),
                )),
                future_latest: None,
            },
            1,
        ));
        engine.schema_state.store(SCHEMA_VALID, Ordering::Release);
        Arc::new(engine)
    }

    /// Every permit of `engine`'s fan-out limiter, held by the caller.
    fn hold_fanout(engine: &PostgisEngine) -> tokio::sync::OwnedSemaphorePermit {
        let limiter = fanout_limiter(engine.pool_key_label(), fanout_width(engine.pool()));
        let width = limiter.available_permits() as u32;
        limiter
            .try_acquire_many_owned(width)
            .expect("no one else holds the test's limiter")
    }

    /// `engine`'s layer at [`map_fill_end`] drawn on a thread of its own
    /// under a request deadline 50 ms away, as the render executor runs it:
    /// whether it drew, and when it answered.
    fn render_under_deadline(
        engine: &Arc<PostgisEngine>,
        parameter: Option<&'static str>,
    ) -> (Result<(), DataServerError>, Duration) {
        use ds_core::map_engine::{MapEngine, OutputCrs};
        let engine = Arc::clone(engine);
        let (answer, answered) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let started = Instant::now();
            let _deadline = ds_core::deadline::enter(Some(started + Duration::from_millis(50)));
            let tile = engine.get_raster_tile(
                [0.0, 0.0, 30.0, 70.0],
                8,
                8,
                Some(map_fill_end()),
                &OutputCrs::Wgs84,
                parameter,
                None,
                None,
            );
            let _ = answer.send((tile.map(drop), started.elapsed()));
        });
        answered
            .recv_timeout(Duration::from_secs(20))
            .expect("the render answers at its deadline")
    }

    fn assert_ended_at_the_request_deadline(answer: (Result<(), DataServerError>, Duration)) {
        let (tile, elapsed) = answer;
        assert!(
            matches!(tile, Err(DataServerError::DeadlineExceeded)),
            "{tile:?}"
        );
        assert!(
            elapsed < crate::MAP_FILL_GRACE,
            "answered after {elapsed:?}: a fill that has not started ends at the request deadline"
        );
    }

    /// A station frame's read waits for the pool key's fan-out permit until
    /// the render's request deadline, then is `DeadlineExceeded`, and a
    /// render waits for another's read of its frame no longer either.
    #[test]
    fn a_station_frame_fill_waits_no_longer_than_the_request_deadline() {
        let engine = map_fill_station_engine("test-map-fill-station-permit");
        let held = hold_fanout(&engine);
        assert_ended_at_the_request_deadline(render_under_deadline(&engine, Some("t2m")));
        drop(held);

        let engine = map_fill_station_engine("test-map-fill-station-claim");
        let parameter =
            crate::station_map::layer_parameter(engine.config(), Some("t2m")).expect("t2m");
        let key = crate::station_map::frame_key(&engine, parameter, map_fill_end());
        let cache = ds_render::station_symbols::frame_cache();
        let ds_cache::CacheEntry::Vacant(claim) =
            cache.get_value_or_guard_untracked(&key, Duration::ZERO)
        else {
            panic!("the frame is neither cached nor being read");
        };
        assert_ended_at_the_request_deadline(render_under_deadline(&engine, Some("t2m")));
        drop(claim);
    }

    /// An events window's read takes one of the pool key's fan-out permits,
    /// as the station frames and the EDR area paths do, and waits for it
    /// until the render's request deadline; a render waits for another's
    /// read of its window no longer either.
    #[test]
    fn an_events_window_fill_takes_a_fanout_permit_and_waits_no_longer_than_the_deadline() {
        let engine = map_fill_events_engine("test-map-fill-events-permit");
        let held = hold_fanout(&engine);
        assert_ended_at_the_request_deadline(render_under_deadline(&engine, None));
        drop(held);

        let engine = map_fill_events_engine("test-map-fill-events-claim");
        let shape = engine.config().events().expect("events shape").clone();
        let key = crate::maps::window_key(&engine, &shape, &engine.cache().load(), map_fill_end());
        let ds_cache::CacheEntry::Vacant(claim) =
            crate::maps::strike_window_cache().get_value_or_guard_untracked(&key, Duration::ZERO)
        else {
            panic!("the window is neither cached nor being read");
        };
        assert_ended_at_the_request_deadline(render_under_deadline(&engine, None));
        drop(claim);
    }

    // ---- #1061: a station list cut at max_locations ------------------------

    fn station(id: &str) -> crate::metadata::FeatureStation {
        crate::metadata::FeatureStation {
            id: id.into(),
            label: format!("Station {id}"),
            lat: 60.0,
            lon: 25.0,
            properties: Arc::new(HashMap::from([(
                "territory".to_string(),
                ds_core::feature::PropertyValue::String("FI".into()),
            )])),
        }
    }

    fn served_ids(engine: &PostgisEngine) -> Vec<String> {
        use ds_core::feature::FeatureQuery;
        use ds_core::feature_engine::FeatureEngine;
        let edr: Vec<String> = engine
            .get_locations()
            .unwrap()
            .iter()
            .map(|l| l.id.clone())
            .collect();
        let features: Vec<String> = engine
            .get_features(&FeatureQuery::default())
            .unwrap()
            .features
            .into_iter()
            .map(|f| f.id)
            .collect();
        assert_eq!(edr, features, "/locations and Features serve one list");
        assert_eq!(engine.feature_count(), edr.len());
        edr
    }

    /// Stations-only mode: `build_locations` fetches `max_locations + 1`
    /// rows, and `fetch_station_rows` caps them with `of_station_rows`; a
    /// fourth row with a cap of three keeps the first three in query order,
    /// flags the list and degrades `/health`, before the first ping and with
    /// the database reachable.
    #[test]
    fn stations_only_list_past_the_cap_is_truncated_and_degraded() {
        let mut cfg = stations_engine_config(&["territory"]);
        cfg.max_locations = 3;
        let engine = engine_with(cfg);
        assert!(matches!(
            engine.config().location_source,
            crate::schema::LocationSource::Stations(_)
        ));

        let rows = ["a", "b", "c", "d"].map(station).to_vec();
        let set = crate::metadata::LocationSet::of_station_rows(engine.config(), rows);
        engine.cache().store(CollectionMeta::build(
            engine.config(),
            set,
            crate::metadata::TemporalRead::default(),
            1,
        ));
        engine.schema_state.store(SCHEMA_VALID, Ordering::Release);

        assert!(engine.locations_truncated());
        assert_eq!(engine.locations_cut(), Some(LocationsCut::Stations));
        assert_eq!(served_ids(&engine), ["a", "b", "c"]);
        let cut = LiveHealth::LocationsTruncated {
            max_locations: 3,
            cut: LocationsCut::Stations,
        };
        assert_eq!(engine.live_health(), Some(cut));
        engine.health.record_ping(true);
        assert_eq!(engine.live_health(), Some(cut));
        // An unreachable database is the more urgent reason.
        engine.health.record_ping(false);
        assert_eq!(engine.live_health(), Some(LiveHealth::Unreachable));
    }

    /// Stations-only mode at and under the cap: no flag, and `/health`
    /// follows the ping alone.
    #[test]
    fn stations_only_list_within_the_cap_is_complete() {
        let mut cfg = stations_engine_config(&["territory"]);
        cfg.max_locations = 3;
        let engine = engine_with(cfg);
        for rows in [vec!["a", "b"], vec!["a", "b", "c"]] {
            let rows: Vec<_> = rows.into_iter().map(station).collect();
            let n = rows.len();
            let set = crate::metadata::LocationSet::of_station_rows(engine.config(), rows);
            engine.cache().store(CollectionMeta::build(
                engine.config(),
                set,
                crate::metadata::TemporalRead::default(),
                1,
            ));
            engine.schema_state.store(SCHEMA_VALID, Ordering::Release);
            assert!(!engine.locations_truncated());
            assert_eq!(served_ids(&engine).len(), n);
            assert_eq!(
                engine.live_health(),
                None,
                "boot snapshot until the first ping"
            );
        }
        engine.health.record_ping(true);
        assert_eq!(engine.live_health(), Some(LiveHealth::Ready));
    }

    /// The observations-only mode (A), merged by the `merge_table` that
    /// `fetch_observation_rows` runs per table: two per-table result sets,
    /// ids deduplicated across them (first geometry wins), four distinct
    /// reporters against a cap of three. The first three are kept in query
    /// order and the in-memory position query no longer finds the fourth.
    #[test]
    fn observations_only_list_past_the_cap_is_truncated_and_degraded() {
        let mut cfg = stations_engine_config(&[]);
        cfg.location_source = crate::schema::LocationSource::Observations;
        cfg.max_locations = 3;
        let engine = engine_with(cfg);

        let tables = [
            vec![("a", 24.0, 60.0), ("b", 25.0, 61.0)],
            vec![("a", 0.0, 0.0), ("c", 26.0, 62.0), ("d", 27.0, 63.0)],
        ];
        let mut merged = crate::metadata::DerivedLocations::new(engine.config().max_locations);
        let mut stopped = false;
        for rows in &tables {
            let more = merged
                .merge_table(rows, |r| Ok(r.0.to_string()), |r| Ok((r.2, r.1)))
                .unwrap();
            if !more {
                stopped = true;
                break;
            }
        }
        assert!(stopped, "reading stops at the first station past the cap");
        let set = merged.finish();
        engine.cache().store(CollectionMeta::build(
            engine.config(),
            set,
            crate::metadata::TemporalRead::default(),
            1,
        ));
        engine.schema_state.store(SCHEMA_VALID, Ordering::Release);

        assert!(engine.locations_truncated());
        assert_eq!(served_ids(&engine), ["a", "b", "c"]);
        // "a" keeps its first table's geometry.
        let locations = engine.get_locations().unwrap();
        assert_eq!(locations[0].longitude, 24.0);
        assert_eq!(locations.by_id("c").unwrap().latitude, 62.0);
        let meta = engine.load_meta();
        // Requests share the refresh's snapshot, never a copy (#1083).
        assert!(Arc::ptr_eq(&locations, &meta.locations));
        assert_eq!(
            nearest_in_memory(&meta, 26.0, 62.0, 1_000.0).as_deref(),
            Some("c")
        );
        assert_eq!(nearest_in_memory(&meta, 27.0, 63.0, 1_000.0), None);
        engine.health.record_ping(true);
        assert_eq!(
            engine.live_health(),
            Some(LiveHealth::LocationsTruncated {
                max_locations: 3,
                cut: LocationsCut::Stations,
            })
        );
    }

    #[test]
    fn nearest_in_memory_returns_closest_within_radius() {
        let meta = meta_with(vec![
            loc("helsinki", 24.94, 60.17),
            loc("espoo", 24.66, 60.21),
            loc("tampere", 23.76, 61.50),
        ]);
        // A point right next to Helsinki resolves to Helsinki.
        let id = nearest_in_memory(&meta, 24.95, 60.16, 25_000.0).unwrap();
        assert_eq!(id, "helsinki");
    }

    /// Stations at one place are equally near: the first id in byte order
    /// answers, whatever order the location list came in, and an id that
    /// sorts before it does not win from farther away.
    #[test]
    fn nearest_in_memory_breaks_a_tie_by_station_id() {
        let mut locations = vec![
            loc("b-second-scheme", 24.94, 60.17),
            loc("B-first-scheme", 24.94, 60.17),
            loc("a-third-scheme", 24.94, 60.17),
            loc("A-farther", 24.96, 60.17),
        ];
        for turn in 0..locations.len() {
            locations.rotate_left(1);
            for reversed in [false, true] {
                let mut list = locations.clone();
                if reversed {
                    list.reverse();
                }
                // On the place itself, and beside it.
                for (lon, lat) in [(24.94, 60.17), (24.93, 60.16)] {
                    assert_eq!(
                        nearest_in_memory(&meta_with(list.clone()), lon, lat, 25_000.0).as_deref(),
                        Some("B-first-scheme"),
                        "turn {turn}, reversed {reversed}"
                    );
                }
            }
        }
    }

    #[test]
    fn nearest_in_memory_none_when_all_outside_radius() {
        let meta = meta_with(vec![loc("tampere", 23.76, 61.50)]);
        // ~250 km away with a 25 km radius → nothing in range.
        assert!(nearest_in_memory(&meta, 24.95, 60.16, 25_000.0).is_none());
    }

    fn dummy_stations() -> crate::schema::StationsMapping {
        crate::schema::StationsMapping {
            table: crate::schema::QualifiedTable {
                schema: "public".into(),
                table: "stations".into(),
            },
            id_col: "id".into(),
            label_col: "name".into(),
            geom_col: "geom".into(),
            property_cols: vec![],
            where_clause: None,
        }
    }

    fn dummy_long_obs() -> crate::schema::ObservationSchema {
        crate::schema::ObservationSchema::Long(crate::schema::LongShape {
            table: crate::schema::QualifiedTable {
                schema: "public".into(),
                table: "obs".into(),
            },
            station_fk_col: "station_id".into(),
            time_col: "time".into(),
            time_col_tz: None,
            param_col: "param".into(),
            value_col: "value".into(),
            geom_col: None,
        })
    }
}
