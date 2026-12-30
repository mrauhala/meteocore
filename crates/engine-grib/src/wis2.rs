//! WIS2 notifications of a `[grib.files]` source's files, `[grib.wis2]`
//! (#1765).
//!
//! The scan finds a source's files by asking for the names they would have.
//! A notification says that one exists and how large it is, so the catalog
//! gains it without a request. Nothing is downloaded here: maps and queries
//! read the messages in place, as they do of any source.
//!
//! - **Which file**: the notification's canonical link, as a path below
//!   `data_path` ([`AnnouncedUnder`]), names one of the files the
//!   configuration describes, or it is ignored. The file is read below
//!   `data_path` whatever host the link names, so a notification cannot
//!   choose what the server connects to. What the file holds follows from
//!   its name and its own header, as for a file found.
//! - **When**: each notification is folded into the prober's state at once,
//!   in memory; the catalog is built at most every [`SETTLE`].
//! - **What was missed**: the scans go on every `poll_interval_secs`, and one
//!   is made as soon as the subscription is up, first or again. The prober
//!   asks for the files the feed passed over, and for all of a run that
//!   began while nobody listened (`ds_storage::discovery`, "Files
//!   announced").
//!
//! It all runs in the source's one poll loop, on the poll runtime.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwapOption;
use chrono::{DateTime, Utc};
use ds_core::config::{GribWis2Config, Wis2Config};
use ds_core::discovery::LearnedRecords;
use ds_core::error::DataServerError;
use ds_core::health::LiveStatus;
use ds_poll::{FirstTick, Shutdown, ShutdownOnDrop};
use ds_storage::discovery::Announced;
use ds_storage::object_store::path::Path;
use ds_wis2::{
    AnnouncedUnder, Notification, RecordLearner, Status, StatusSnapshot, Subscriber,
    SubscriberOptions,
};
use tokio::time::Instant;

use crate::catalog::MAX_MESSAGE_LEN;
use crate::files::FileSource;
use crate::{GribEngine, ScanMode};

/// How long after a file is announced the catalog is built with it, and with
/// every other announced meanwhile: a producer announces many a second.
const SETTLE: Duration = Duration::from_secs(2);

/// How often the subscription is looked at.
const CHECK_INTERVAL: Duration = Duration::from_secs(5);

/// The wait before a subscription that ended is made anew.
const RESPAWN_DELAY: Duration = Duration::from_secs(30);

pub(crate) struct Wis2Source {
    config: Wis2Config,
    stale_after: chrono::Duration,
    links: AnnouncedUnder,
    /// The key of `data_path`'s directory in the store.
    base: Path,
    /// The collections the source is served as.
    collections: Vec<String>,
    status: ArcSwapOption<Status>,
    /// When a file of the source was last announced, in Unix seconds; when
    /// the source was built before the first.
    announced: AtomicI64,
    records: RecordLearner,
}

impl Wis2Source {
    pub(crate) fn new(
        config: &GribWis2Config,
        data_path: &str,
        base: Path,
        collections: Vec<String>,
    ) -> Result<Self, DataServerError> {
        let others = config.download_allowlist.iter().map(|url| url.as_str());
        Ok(Self {
            config: config.subscription(),
            stale_after: config.stale_after()?,
            links: AnnouncedUnder::new(std::iter::once(data_path).chain(others)),
            base,
            collections,
            status: ArcSwapOption::empty(),
            announced: AtomicI64::new(Utc::now().timestamp()),
            records: RecordLearner::default(),
        })
    }

    /// The key of the file `n` is about, if it is below `data_path`.
    fn key(&self, n: &Notification) -> Option<Path> {
        let link = n.link("deletion").filter(|_| n.is_deletion());
        let link = link.or_else(|| n.canonical_link())?;
        let below = Path::from_url_path(self.links.path_below(&link.href)?).ok()?;
        Some(self.base.parts().chain(below.parts()).collect())
    }

    /// Fold `n` into what is known of `files`. Returns whether there is a
    /// file the catalog lacks. No I/O.
    pub(crate) fn apply(&self, files: &FileSource, n: &Notification, now: DateTime<Utc>) -> bool {
        let Some(key) = self.key(n) else {
            return false;
        };
        let (ours, new) = files.with_prober(|prober| {
            if n.is_deletion() {
                return (prober.announce_removal(&key, now), false);
            }
            // A size is not taken on trust; without one the scan asks.
            let size = n.canonical_link().and_then(|link| link.length);
            let size = size.filter(|size| (1..=MAX_MESSAGE_LEN).contains(size));
            match prober.announce(&key, size, now) {
                Announced::Other => (false, false),
                Announced::Known => (true, false),
                Announced::New => (true, true),
            }
        });
        if ours {
            self.announced.store(now.timestamp(), Ordering::Relaxed);
            for collection in &self.collections {
                self.records.learn(collection, n);
            }
        }
        new
    }

    /// The source's poll loop: its scans, and between them the files
    /// announced.
    pub(crate) async fn run(&self, engine: &GribEngine, files: &FileSource, shutdown: &Shutdown) {
        let label = engine.collection_id.as_str();
        let interval = Duration::from_secs(engine.source.config.poll_interval_secs);
        let mut scans = shutdown.ticker(interval, FirstTick::Skip);
        let mut checks = shutdown.ticker(CHECK_INTERVAL, FirstTick::Skip);
        // A loop restarted after a panic knows nothing of the feed before.
        files.with_prober(|prober| prober.set_listening(false));
        while !shutdown.is_shutdown() {
            let ended = Arc::new(Shutdown::new());
            // A panic below ends the subscription too.
            let _ended = ShutdownOnDrop(ended.clone());
            let status = Arc::new(Status::new());
            let mut notifications = match SubscriberOptions::from_config(&self.config, label) {
                Ok(options) => {
                    self.status.store(Some(status.clone()));
                    let label = label.to_owned();
                    Some(Subscriber::spawn(options, label, ended, status.clone()))
                }
                Err(e) => {
                    tracing::error!("[{label}] grib/wis2: cannot subscribe: {e}");
                    None
                }
            };
            let mut session = Session::default();
            let mut publish_at: Option<Instant> = None;
            let mut respawn_at = notifications
                .is_none()
                .then(|| Instant::now() + RESPAWN_DELAY);
            loop {
                let due = publish_at.unwrap_or_else(Instant::now);
                let respawn = respawn_at.unwrap_or_else(Instant::now);
                // The timers first: a backlog of notifications must not
                // hold up the scans.
                tokio::select! {
                    biased;
                    _ = shutdown.wait() => break,
                    _ = scans.tick() => {
                        self.scan(engine, files, &mut session, &status);
                        publish_at = None;
                    }
                    _ = checks.tick() => {
                        if session.update(files, &status.snapshot()) {
                            self.scan(engine, files, &mut session, &status);
                            publish_at = None;
                        }
                    }
                    _ = tokio::time::sleep_until(due), if publish_at.is_some() => {
                        engine.publish_announced(files, Utc::now());
                        publish_at = None;
                    }
                    _ = tokio::time::sleep_until(respawn), if respawn_at.is_some() => break,
                    n = receive(&mut notifications), if notifications.is_some() => match n {
                        Some(n) => {
                            if self.apply(files, &n, Utc::now()) {
                                publish_at.get_or_insert_with(|| Instant::now() + SETTLE);
                            }
                        }
                        None => {
                            tracing::warn!(
                                "[{label}] grib/wis2: the subscription ended, a new one is made \
                                 in {} s",
                                RESPAWN_DELAY.as_secs()
                            );
                            status.set_disconnected();
                            session.update(files, &status.snapshot());
                            notifications = None;
                            respawn_at = Some(Instant::now() + RESPAWN_DELAY);
                        }
                    },
                }
            }
        }
        tracing::info!("Collection '{label}': GRIB poll loop shutting down");
    }

    fn scan(
        &self,
        engine: &GribEngine,
        files: &FileSource,
        session: &mut Session,
        status: &Status,
    ) {
        session.update(files, &status.snapshot());
        if let Err(e) = engine.scan_once() {
            tracing::warn!(
                "Collection '{}': GRIB poll failed: {e}",
                engine.collection_id
            );
        }
    }

    #[cfg(test)]
    pub(crate) fn set_status(&self, status: Arc<Status>) {
        self.status.store(Some(status));
    }

    pub(crate) fn health(&self, now: DateTime<Utc>) -> LiveStatus {
        let degraded = |reason| LiveStatus::Degraded { reason };
        let snap = self.status.load().as_ref().map(|status| status.snapshot());
        let Some(snap) = snap else {
            return degraded("connecting to WIS2 broker");
        };
        if !snap.connected {
            return match snap.disconnected_for_secs {
                Some(secs) if secs < self.config.degrade_after_secs => LiveStatus::Ready,
                Some(_) => degraded("WIS2 broker disconnected"),
                None => degraded("connecting to WIS2 broker"),
            };
        }
        if !snap.subscribed {
            return degraded("WIS2 subscription not acknowledged");
        }
        // Not degraded for the first of them to come: runs may be half a day
        // apart, and the scan found what was there.
        let silent = now.timestamp() - self.announced.load(Ordering::Relaxed);
        if silent > self.stale_after.num_seconds() {
            return degraded("no file announced over WIS2 within stale_after");
        }
        LiveStatus::Ready
    }
}

async fn receive(
    from: &mut Option<tokio::sync::mpsc::Receiver<Notification>>,
) -> Option<Notification> {
    match from {
        Some(from) => from.recv().await,
        None => std::future::pending().await,
    }
}

/// The subscription as the prober was last told of it.
#[derive(Default)]
pub(crate) struct Session {
    up: bool,
    reconnects: u64,
}

impl Session {
    /// Tell the prober of a change. An interruption since the last look, one
    /// that is over included, may have lost notifications. Returns whether
    /// the subscription has just come up, when a scan is due.
    pub(crate) fn update(&mut self, files: &FileSource, now: &StatusSnapshot) -> bool {
        let up = now.connected && now.subscribed;
        let interrupted = self.up && (!up || now.reconnects_total != self.reconnects);
        let came_up = up && (!self.up || interrupted);
        self.up = up;
        self.reconnects = now.reconnects_total;
        if interrupted {
            files.with_prober(|prober| prober.set_listening(false));
        }
        if came_up {
            files.with_prober(|prober| prober.set_listening(true));
        }
        came_up
    }
}

impl GribEngine {
    fn wis2(&self) -> Option<&Wis2Source> {
        match &self.source.scan_mode {
            ScanMode::Files(files) => files.wis2(),
            _ => None,
        }
    }

    /// The health of the source's WIS2 subscription, `[grib.wis2]`, for each
    /// collection with data the source is served as. Empty without one: the
    /// scans alone say nothing of the source between them.
    pub fn live_health(&self) -> Vec<(String, LiveStatus)> {
        let Some(wis2) = self.wis2() else {
            return Vec::new();
        };
        let health = wis2.health(Utc::now());
        if self.source.config.level_types.is_none() {
            let has_data = !self.source.catalog.load().runs.is_empty();
            let own = has_data.then(|| (self.collection_id.clone(), health));
            return own.into_iter().collect();
        }
        let views = self.level_collections().into_iter();
        views.map(|view| (view.collection_id, health)).collect()
    }

    /// Fold one notification in as the poll loop does, and serve the file it
    /// announces. No-op without `[grib.wis2]`. Lets tests feed notifications
    /// without a broker.
    pub fn apply_notification(&self, n: &Notification) {
        if let ScanMode::Files(files) = &self.source.scan_mode {
            let now = Utc::now();
            if files.wis2().is_some_and(|wis2| wis2.apply(files, n, now)) {
                self.publish_announced(files, now);
            }
        }
    }

    /// The subscription's counters for `/metrics`, once it was made.
    pub fn wis2_status(&self) -> Option<StatusSnapshot> {
        let status = self.wis2()?.status.load();
        status.as_ref().map(|status| status.snapshot())
    }

    /// Learn the discovery records the notifications name into `records`.
    pub fn learn_records_into(&self, records: Arc<LearnedRecords>) {
        if let Some(wis2) = self.wis2() {
            wis2.records.connect(records);
        }
    }
}
