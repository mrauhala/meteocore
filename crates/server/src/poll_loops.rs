//! The one way an engine's poll loop is spawned: under [`ds_poll::supervise`],
//! which starts a loop that panicked again, with its panics on `/metrics`
//! and its collections `degraded` in `/health` meanwhile.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

use ds_poll::PollLoop;
use prometheus::{IntCounterVec, Opts};

use crate::admin::{per_collection, CollectionHealth, CollectionStatus, ServerState};

static POLL_LOOP_PANICS_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    per_collection(
        IntCounterVec::new(
            Opts::new(
                "poll_loop_panics_total",
                "Panics of a collection's background poll loop, each restarted after a backoff; \
                 the collection serves the data it had meanwhile",
            ),
            &["collection"],
        )
        .unwrap(),
    )
});

/// Spawn `engine`'s poll loop, supervised, on the background poll runtime
/// (Critical Rule 6). Never spawn a `poll_loop()` bare: a panic in it would
/// end the collection's polling until a restart, as a reload reuses the
/// engine of an unchanged collection.
pub(crate) fn spawn<E: PollLoop>(engine: &Arc<E>) {
    // At 0 from the start, so `increase()` sees the first panic.
    POLL_LOOP_PANICS_TOTAL.with_label_values(&[engine.collection_id()]);
    crate::poll_runtime().spawn(ds_poll::supervise(engine.clone(), |id| {
        POLL_LOOP_PANICS_TOTAL.with_label_values(&[id]).inc();
    }));
}

/// Overlay `health` with the engines whose poll loop has panicked and not
/// yet run on: every collection such an engine serves is `Degraded`, a
/// GRIB source's level collections and a PVOL source's radar sites
/// included. A `Failed` or `Loading` entry keeps its status. `/health` is
/// public, so the reason leaves the panic's message to the log.
pub(crate) fn degrade_panicking(state: &ServerState, health: &mut [CollectionHealth]) {
    let mut panicking: HashMap<String, u32> = HashMap::new();
    macro_rules! collect {
        ($($field:ident),* $(,)?) => {$(
            for engine in state.$field.read().unwrap_or_else(|e| e.into_inner()).iter() {
                let panics = engine.lifecycle().consecutive_panics();
                if panics > 0 {
                    panicking.insert(engine.collection_id().to_owned(), panics);
                }
            }
        )*};
    }
    collect!(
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
    if panicking.is_empty() {
        return;
    }
    let mut derived: HashMap<String, u32> = HashMap::new();
    for engine in state
        .grib_engines
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
    {
        if let Some(&panics) = panicking.get(engine.collection_id()) {
            for view in engine.level_collections() {
                derived.insert(view.collection_id().to_owned(), panics);
            }
        }
    }
    for (base, sites) in state
        .pvol_sites
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
    {
        if let Some(&panics) = panicking.get(base) {
            derived.extend(sites.keys().map(|nod| (format!("{base}-{nod}"), panics)));
        }
    }
    panicking.extend(derived);
    for h in health {
        if !matches!(
            h.status,
            CollectionStatus::Ready | CollectionStatus::Degraded
        ) {
            continue;
        }
        if let Some(panics) = panicking.get(&h.id) {
            h.status = CollectionStatus::Degraded;
            h.error = Some(format!(
                "background polling panicked {panics} time(s) in a row; serving the data already \
                 loaded (the server log has the panic)"
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ds_poll::Shutdown;
    use std::time::Duration;

    /// `inner`'s collection and lifecycle, with a loop whose polls panic.
    struct Panicking<E>(Arc<E>);

    impl<E: PollLoop> PollLoop for Panicking<E> {
        fn collection_id(&self) -> &str {
            self.0.collection_id()
        }
        fn lifecycle(&self) -> &Shutdown {
            self.0.lifecycle()
        }
        fn poll_interval(&self) -> Duration {
            self.0.poll_interval()
        }
        async fn run_poll_loop(&self) {
            panic!("a malformed file");
        }
    }

    /// A panic shows on `/metrics` and in `/health`, over the engine's own
    /// `Ready`, for every radar site of the source, and leaves the other
    /// collections as they were.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_panicking_poll_loop_degrades_its_collections() {
        let testdata = concat!(env!("CARGO_MANIFEST_DIR"), "/../../testdata");
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        let cap = |id: &str| {
            format!(
                "[[collections]]\nid = \"{id}\"\ntitle = \"t\"\ndescription = \"d\"\n\
                 engine_type = \"cap\"\napis = [\"features\"]\n\
                 [collections.cap]\ndata_path = \"{testdata}/cap\"\n"
            )
        };
        std::fs::write(
            &config,
            [
                "[server]\nhost = \"127.0.0.1\"\nport = 8000\n",
                &cap("panic-cap"),
                &cap("calm-cap"),
            ]
            .concat(),
        )
        .unwrap();
        let state = crate::watcher::tests::build_state(&config);
        let status = |id: &str| {
            crate::admin::effective_health(&state)
                .into_iter()
                .find(|h| h.id == id)
                .map(|h| (h.status, h.error))
                .unwrap()
        };
        assert_eq!(status("panic-cap"), (CollectionStatus::Ready, None));

        let engine = state
            .cap_engines
            .read()
            .unwrap()
            .iter()
            .find(|e| e.collection_id() == "panic-cap")
            .unwrap()
            .clone();
        // The spawn itself, awaited until its first panic is recorded.
        let counted = POLL_LOOP_PANICS_TOTAL.with_label_values(&["panic-cap"]);
        spawn(&Arc::new(Panicking(engine.clone())));
        tokio::time::timeout(Duration::from_secs(60), async {
            while counted.get() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the panic is counted");
        let (now, reason) = status("panic-cap");
        assert_eq!(now, CollectionStatus::Degraded);
        let reason = reason.unwrap();
        assert!(reason.contains("polling panicked"), "{reason}");
        assert!(!reason.contains("malformed"), "{reason}");
        assert_eq!(status("calm-cap"), (CollectionStatus::Ready, None));
        engine.shutdown();

        // Every radar site of a source is served by its one loop.
        let site = crate::admin::RegisteredSite {
            label: "Radar".into(),
            parameters: Vec::new(),
            slot: Default::default(),
        };
        state
            .pvol_sites
            .write()
            .unwrap()
            .insert("panic-cap".into(), [("abc".to_owned(), site)].into());
        let entry = |id: &str, status| CollectionHealth {
            id: id.into(),
            engine_type: "odim-volume".into(),
            status,
            error: None,
        };
        let mut health = [
            entry("panic-cap-abc", CollectionStatus::Ready),
            entry("panic-cap-other", CollectionStatus::Ready),
            entry("panic-cap", CollectionStatus::Failed),
        ];
        degrade_panicking(&state, &mut health);
        assert_eq!(
            health.map(|h| h.status),
            [
                CollectionStatus::Degraded,
                CollectionStatus::Ready,
                CollectionStatus::Failed
            ]
        );
    }
}
