//! The memory plan (#1312): every cache and admission budget fitted to the
//! memory the process may use, shown next to its configured size, and in
//! `[memory] mode = "auto"` applied ([`apply`]).
//!
//! The total comes from [`detect`]: `[memory] total_mb`, else a cgroup
//! limit, else the host's memory, read once at boot ([`read_at_boot`]).
//! The plan is `ds_cache::plan::grant::plan` over the rows of
//! `cache_plan::snapshot`, with the memory outside the caches measured
//! where `/metrics` can read it, and with what no collection can reach
//! ([`unreachable`]). `cache_plan::log` computes it at boot and after every
//! accepted reload ([`replan`]); `/admin/cache-plan` and `/metrics` show
//! the last one ([`last`], [`update_gauges`]).
//!
//! `auto` resizes every cache and budget no setting pins to its grant,
//! through the resize its registration hands the plan
//! (`ds_cache::plan::apply`), right after the plan is fitted: so at boot
//! and after every accepted reload, and every re-plan tick of the memory
//! governor between them (`crate::governor`, #1315), which applies only
//! the grants that move far enough, and caps the caches the pressure valve
//! lowered. Every size changed counts in `cache_plan_changes_total`. A warm cache, one holding more than its
//! grant, shrinks by at most a quarter at once (`grant::bounded`); a cache
//! no collection can reach keeps its size while it holds nothing, and a
//! budget no collection can reach keeps its size. `report` resizes nothing,
//! but gives back its configured size to each one `auto` had resized.

pub(crate) mod detect;

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex, OnceLock};

use ds_cache::plan::grant::{self, Baseline, Grant, Hold, Inputs, Plan, Reason};
use ds_cache::plan::{Entry, Kind, Row, Scope, SizeSource};
use ds_core::config::{CollectionConfig, MemoryMode};
use prometheus::{IntGauge, IntGaugeVec, Opts};
use serde_json::{json, Value};
use tracing::warn;

use crate::admin::{MemoryReading, ServerState};
use crate::cache_plan::mib;

pub(crate) use detect::{gib, Total};

/// The memory facts, read once.
static READING: OnceLock<detect::Reading> = OnceLock::new();

/// Read the memory facts: the cgroup limit, and the host's memory with
/// what is available at boot. `main` calls this before the first load;
/// without it (tests), the first plan does.
pub(crate) fn read_at_boot() -> &'static detect::Reading {
    READING.get_or_init(|| detect::read(Path::new("/")))
}

/// Whether the plan applies its sizes: `[memory] mode = "auto"` with a
/// total, `[memory] total_mb` or one detected. `[memory.caches]` leaves
/// a size the plan would set to it then, and applies it itself otherwise
/// (#1313).
pub(crate) fn plans_sizes(mode: MemoryMode, total_mb: Option<u64>) -> bool {
    plans_sizes_with(mode, total_mb, read_at_boot())
}

/// [`plans_sizes`] over `reading`: the condition [`apply`] applies a plan
/// on, `auto` with the total [`report_for`] fits one to.
pub(crate) fn plans_sizes_with(
    mode: MemoryMode,
    total_mb: Option<u64>,
    reading: &detect::Reading,
) -> bool {
    mode == MemoryMode::Auto && detect::total(total_mb, reading).is_some()
}

/// The total the memory pressure valve holds the process to (#1315): the
/// plan's, where [`plans_sizes`] holds and the total is `[memory] total_mb`
/// or a cgroup limit's share. `None` with a total taken from the host's
/// memory, a share of what a shared host had free at boot, which the valve
/// does not act on.
pub(crate) fn valve_total(mode: MemoryMode, total_mb: Option<u64>) -> Option<u64> {
    valve_total_with(mode, total_mb, read_at_boot())
}

/// [`valve_total`] over `reading`.
pub(crate) fn valve_total_with(
    mode: MemoryMode,
    total_mb: Option<u64>,
    reading: &detect::Reading,
) -> Option<u64> {
    let total = detect::total(total_mb, reading).filter(|_| mode == MemoryMode::Auto)?;
    matches!(
        total.source,
        detect::Source::Configured | detect::Source::Cgroup(_)
    )
    .then_some(total.bytes)
}

/// A plan and the total it was fitted to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Report {
    /// `None` when neither `[memory] total_mb` nor the system gives one.
    pub total: Option<Total>,
    /// The cgroup's `memory.low`: reported, not used.
    pub low_bytes: Option<u64>,
    /// The plan: in `auto`, what applying it can do now, each cache no
    /// lower than it can take now (`grant::Least`, `Reason::Held`) and the
    /// rest fitted around that.
    pub plan: Option<Plan>,
    /// In `auto`, the plan as if every size could be taken at once: what
    /// `plan` holds back from. `None` in `report`, whose `plan` it is.
    pub ideal: Option<Plan>,
    /// `[memory] mode` of the accepted config.
    pub mode: MemoryMode,
    /// What [`apply`] resized, cleared or meant to, when the plan was
    /// fitted.
    pub changes: Vec<Change>,
    /// In `auto`, the capacity above the ideal plan that applying it could
    /// not take away yet ([`unapplied`]); 0 in `report`.
    pub unapplied_bytes: u64,
}

/// Why a cache did not get its ideal size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Held {
    /// The plan held it ([`Hold::Warm`]): it is warm, one resize evicts at
    /// most a quarter of what it holds (`grant::bounded`), and the next
    /// reload takes it further.
    Warm,
    /// The plan held it ([`Hold::InPlace`]): a GRIB cache whose hot share
    /// would no longer hold a 0.1° fill, a shrink that stops where the
    /// cache's shards still hold 32 entries each, the floor its engine
    /// sets.
    InPlace,
    /// Its resize stopped short of the plan's size, which the plan did not
    /// foresee.
    Refused,
    /// Its owner was gone before it could be resized.
    Gone,
}

/// One size [`apply`] changed, cleared or meant to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Change {
    pub entry: Entry,
    /// The capacity before, and after.
    pub from_bytes: u64,
    pub to_bytes: u64,
    /// Its ideal size, which `held` says why it does not have; its
    /// configured size when `report` gives that back.
    pub target_bytes: u64,
    /// The plan's reason, or `configured` for a size given back.
    pub reason: String,
    pub held: Option<Held>,
    /// No collection can reach it: its entries were dropped, its capacity
    /// kept.
    pub cleared: bool,
}

static LAST: Mutex<Option<Arc<Report>>> = Mutex::new(None);

/// The report of the last boot or accepted reload.
pub(crate) fn last() -> Option<Arc<Report>> {
    LAST.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// The store gauges (#1307), whose sum the plan reserves as measured heap:
/// the families the dashboard's Memory outside caches panel stacks as
/// "stores".
const STORE_FAMILIES: &[&str] = &[
    "bufr_store_bytes",
    "bufr_snapshot_bytes",
    "bufr_deletion_index_bytes",
    "wis2_dedup_bytes",
    "cap_alert_bytes",
    "nowcast_frame_bytes",
    "period_grid_bytes",
    "grib_unstructured_grid_bytes",
    "pvol_catalog_bytes",
    "netcdf_open_file_bytes",
    "zarr_icechunk_staged_bytes",
    // Not a store, but heap outside the caches' weight all the same (#1314).
    "cache_ghost_ring_bytes",
];

/// Fit `rows` to the accepted config's total, apply the plan as its
/// `[memory] mode` says ([`apply`]), and keep the report. `memory` is what
/// the `/metrics` refresh before it read.
pub(crate) fn replan(state: &ServerState, rows: &[Row], memory: &MemoryReading) -> Arc<Report> {
    let mut report = fit(state, rows, memory);
    // Elastic memory's loans held to this plan before it applies them
    // (#1314).
    crate::governor::bound_to(state, rows, report.plan.as_ref());
    report.changes = apply(&report, rows);
    keep(report, rows)
}

/// The plan at boot, before the startup load builds any collection
/// (#317): fitted over what is registered then, and applied in `auto` only
/// to the process-wide entries (the render caches and budget, which
/// requests fill during the load) and only where it lowers a size. Every
/// cache is empty then, so a shrink keeps nothing a later plan must hold: a
/// grant this partial plan gives above the full one is never applied, one
/// below it the plan fitted once the load settles grows back. An engine's
/// caches and budgets wait for that plan: some engines check them while
/// built (a station grid its grid cache and computation budget). Kept as
/// the last report, so `/admin/cache-plan` and the governor's valve read it
/// during the load.
pub(crate) fn lower_at_boot(state: &crate::admin::AdminState) -> Arc<Report> {
    let memory = crate::admin::refresh_metrics(state);
    let rows = crate::cache_plan::snapshot(state);
    let mut report = fit(state, &rows, &memory);
    report.changes = match (report.mode, &report.plan) {
        (MemoryMode::Auto, Some(_)) => {
            let process: Vec<Row> = rows
                .iter()
                .filter(|row| row.entry.scope == Scope::Process)
                .cloned()
                .collect();
            apply_with(&report, &process, &|row, grant| {
                Some(grant.bytes.min(row.usage.capacity_bytes))
            })
        }
        _ => Vec::new(),
    };
    keep(report, &rows)
}

/// The plan fitted again as the startup load publishes a collection
/// (#317), applying nothing: kept as the last report, so the governor's
/// pressure valve finds a grant and a floor for every cache registered so
/// far, a later collection's included, rather than only those the boot
/// report saw. Sizes move once the load settles.
pub(crate) fn refit_during_load(state: &crate::admin::AdminState) -> Arc<Report> {
    let memory = crate::admin::refresh_metrics(state);
    let rows = crate::cache_plan::snapshot(state);
    keep(fit(state, &rows, &memory), &rows)
}

/// [`replan`]'s second half for the memory governor's re-plan tick
/// (#1315): `report`, fitted by [`fit`], applied only where `wanted` gives
/// a row a size ([`apply_with`]), counted and kept as the last report.
pub(crate) fn apply_tick(
    mut report: Report,
    rows: &[Row],
    wanted: &dyn Fn(&Row, &Grant) -> Option<u64>,
) -> Arc<Report> {
    report.changes = match (report.mode, &report.plan) {
        (MemoryMode::Auto, Some(_)) => apply_with(&report, rows, wanted),
        _ => Vec::new(),
    };
    keep(report, rows)
}

/// Count `report`'s changes, its unapplied capacity, and keep it as the
/// last report.
fn keep(mut report: Report, rows: &[Row]) -> Arc<Report> {
    count_changes(&report.changes);
    report.unapplied_bytes = unapplied(&report, rows);
    let report = Arc::new(report);
    *LAST.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&report));
    report
}

/// The plan of `rows` for the accepted config, applying nothing.
pub(crate) fn fit(state: &ServerState, rows: &[Row], memory: &MemoryReading) -> Report {
    let baseline = baseline(memory);
    let (configured, mode) = state
        .accepted_load
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map_or((None, MemoryMode::Report), |accepted| {
            (accepted.memory_total_mb(), accepted.memory_mode())
        });
    let collections = state
        .last_collections
        .read()
        .unwrap_or_else(|e| e.into_inner());
    report_for(
        mode,
        configured,
        read_at_boot(),
        rows,
        &collections,
        baseline,
    )
}

/// Apply `report` to the caches and budgets of `rows`, as its mode says,
/// and return what it resized, cleared or meant to (module docs). In
/// `auto`, each entry no setting pins gets its grant, which the plan never
/// sets below what it can take now; shrinks go first. A cache no
/// collection can reach that still holds entries drops them and keeps its
/// capacity. In `report`, or `auto` without a total, each one the plan had
/// resized gets its configured size back.
///
/// A cache the memory governor's pressure valve lowered keeps that ceiling
/// across the reload (`crate::governor::capped`), never below the plan's
/// floor or its range's `min`, until the governor's restore lifts it or a
/// reload gives the cache another source.
pub(crate) fn apply(report: &Report, rows: &[Row]) -> Vec<Change> {
    match (report.mode, &report.plan) {
        (MemoryMode::Auto, Some(_)) => apply_with(report, rows, &|row, grant| {
            Some(crate::governor::capped(&row.entry, grant))
        }),
        _ => restore(rows),
    }
}

/// [`apply`] in `auto`, each row no setting pins resized to the size
/// `wanted` gives it for its grant, or left as it is for `None`. Shrinks
/// go first; a cache no collection can reach is cleared as [`apply`]
/// does, whatever `wanted` says.
pub(crate) fn apply_with(
    report: &Report,
    rows: &[Row],
    wanted: &dyn Fn(&Row, &Grant) -> Option<u64>,
) -> Vec<Change> {
    let Some(plan) = report.plan.as_ref() else {
        return Vec::new();
    };
    let ideal = report.ideal.as_ref().unwrap_or(plan);
    let mut changes = Vec::new();
    let mut moves: Vec<(&Row, &Grant, u64)> = Vec::new();
    for row in rows.iter().filter(|row| !grant::pinned(&row.entry.source)) {
        let Some(grant) = plan.grant(&row.entry) else {
            continue;
        };
        if let Reason::Unreachable(_) = grant.reason {
            // What no collection can read goes, its capacity kept: a cache
            // disabled and grown again would start over at quick_cache's
            // default hot share and without its ghost ring. A budget
            // holds nothing.
            if row.entry.kind == Kind::Cache
                && row.usage.used_bytes > 0
                && ds_cache::plan::clear(&row.entry)
            {
                let live = row.usage.capacity_bytes;
                changes.push(Change {
                    entry: row.entry.clone(),
                    from_bytes: live,
                    to_bytes: live,
                    target_bytes: 0,
                    reason: grant.reason.to_string(),
                    held: None,
                    cleared: true,
                });
            }
            continue;
        }
        match wanted(row, grant) {
            Some(bytes) if bytes != row.usage.capacity_bytes => moves.push((row, grant, bytes)),
            _ => {}
        }
    }
    // Shrinks first: what they free is there before anything grows.
    moves.sort_by_key(|(row, _, bytes)| *bytes > row.usage.capacity_bytes);
    for (row, grant, bytes) in moves {
        let from = row.usage.capacity_bytes;
        let applied = ds_cache::plan::apply(&row.entry, bytes);
        let to = applied.unwrap_or(from);
        let target = ideal.grant(&row.entry).map_or(grant.bytes, |g| g.bytes);
        // Held above its ideal size; one held below it gave way to others.
        let held = match (applied, &grant.reason) {
            (None, _) => Some(Held::Gone),
            (Some(to), _) if to != bytes => Some(Held::Refused),
            (Some(to), Reason::Held(Hold::Warm)) if to > target => Some(Held::Warm),
            (Some(to), Reason::Held(Hold::InPlace)) if to > target => Some(Held::InPlace),
            _ => None,
        };
        let reason = if bytes == grant.bytes {
            grant.reason.to_string()
        } else {
            // Below its grant: a ceiling the pressure valve set.
            format!(
                "held by the memory pressure valve, its grant {}",
                mib(grant.bytes)
            )
        };
        changes.push(Change {
            entry: row.entry.clone(),
            from_bytes: from,
            to_bytes: to,
            target_bytes: target,
            reason,
            held,
            cleared: false,
        });
    }
    changes
}

/// Every size changed: one in `cache_plan_changes_total` for each change
/// that moved a capacity or dropped what a cache held (#1315).
pub(crate) fn count_changes(changes: &[Change]) {
    for change in changes {
        if change.to_bytes != change.from_bytes || change.cleared {
            CACHE_PLAN_CHANGES
                .with_label_values(&[change.entry.id])
                .inc();
        }
    }
}

/// Count one size change of the cache or budget `id` that is not a
/// [`Change`]: a `[memory.caches]` key's.
pub(crate) fn count_change(id: &str) {
    CACHE_PLAN_CHANGES.with_label_values(&[id]).inc();
}

/// Run `resize` and count each capacity it changes among the plan
/// registry's entries: a reload's staged resizes of the caches it reuses,
/// the render caches' and a GRIB or GeoTIFF engine's own (#1315). Returns
/// each change: the entry's key, and its capacity before and after.
pub(crate) fn counting_resizes(
    resize: impl FnOnce(),
) -> Vec<(crate::governor::decide::Key, u64, u64)> {
    let capacities = || -> HashMap<crate::governor::decide::Key, u64> {
        ds_cache::plan::snapshot()
            .into_iter()
            .map(|row| {
                (
                    crate::governor::decide::key(&row.entry),
                    row.usage.capacity_bytes,
                )
            })
            .collect()
    };
    let before = capacities();
    resize();
    let mut changes: Vec<_> = capacities()
        .into_iter()
        .filter_map(|(key, capacity)| {
            let was = *before.get(&key)?;
            (was != capacity).then_some((key, was, capacity))
        })
        .collect();
    changes.sort_by(|a, b| a.0.cmp(&b.0));
    for (key, _, _) in &changes {
        count_change(key.1);
    }
    changes
}

static CACHE_PLAN_CHANGES: LazyLock<prometheus::IntCounterVec> = LazyLock::new(|| {
    let counter = prometheus::IntCounterVec::new(
        Opts::new(
            "cache_plan_changes_total",
            "Size changes of each cache and admission budget of /admin/cache-plan, cache its \
             /metrics family: the memory plan's at boot and on reload in [memory] mode = \
             \"auto\", its re-plan tick's every 5 minutes, the memory pressure valve's, a \
             [memory.caches] key's, a reload's resize by a cache's own setting, and report \
             mode giving a size back (#1315). Each is logged with its reason",
        ),
        &["cache"],
    )
    .unwrap();
    crate::admin::REGISTRY
        .register(Box::new(counter.clone()))
        .unwrap();
    counter
});

/// Register `cache_plan_changes_total`, so `/metrics` lists it before the
/// first change.
pub(crate) fn init_change_counter() {
    LazyLock::force(&CACHE_PLAN_CHANGES);
}

/// The capacity above `report`'s ideal plan of the entries no setting pins
/// once [`apply`] has run: what applying it could not take away yet, warm
/// caches, shrinks that stop in place, resizes refused. 0 in `report` mode,
/// and for what no collection can reach, whose entries are dropped.
pub(crate) fn unapplied(report: &Report, rows: &[Row]) -> u64 {
    let (MemoryMode::Auto, Some(ideal)) =
        (report.mode, report.ideal.as_ref().or(report.plan.as_ref()))
    else {
        return 0;
    };
    rows.iter()
        .filter(|row| !grant::pinned(&row.entry.source))
        .filter_map(|row| {
            let grant = ideal.grant(&row.entry)?;
            if matches!(grant.reason, Reason::Unreachable(_)) {
                return None;
            }
            let after = report
                .changes
                .iter()
                .find(|c| c.entry.id == row.entry.id && c.entry.scope == row.entry.scope)
                .map_or(row.usage.capacity_bytes, |c| c.to_bytes);
            Some(after.saturating_sub(grant.bytes))
        })
        .fold(0u64, u64::saturating_add)
}

/// Give each entry of `rows` whose capacity is the plan's its configured
/// size back.
fn restore(rows: &[Row]) -> Vec<Change> {
    rows.iter()
        .filter(|row| row.planned)
        .map(|row| {
            let from = row.usage.capacity_bytes;
            let restored = ds_cache::plan::restore(&row.entry);
            let to = restored.unwrap_or(from);
            let held = match restored {
                None => Some(Held::Gone),
                Some(to) if to != row.configured_bytes => Some(Held::Refused),
                Some(_) => None,
            };
            Change {
                entry: row.entry.clone(),
                from_bytes: from,
                to_bytes: to,
                target_bytes: row.configured_bytes,
                reason: "configured".into(),
                held,
                cleared: false,
            }
        })
        .collect()
}

/// The INFO block of what [`apply`] changed: each size, old → new, and why;
/// `None` when it changed nothing.
pub(crate) fn changes_block(report: &Report) -> Option<String> {
    if report.changes.is_empty() {
        return None;
    }
    let resized = report
        .changes
        .iter()
        .filter(|c| c.to_bytes != c.from_bytes || c.cleared)
        .count();
    let mut out = match report.mode {
        MemoryMode::Auto => format!(
            "Memory plan applied ([memory] mode = \"auto\"): {resized} of {} sizes changed",
            report.changes.len()
        ),
        MemoryMode::Report => format!(
            "Memory plan ([memory] mode = \"report\"): {resized} of {} sizes the plan had set \
             are back at their configured sizes",
            report.changes.len()
        ),
    };
    if report.unapplied_bytes > 0 {
        let _ = write!(
            out,
            "; {} above the plan until later reloads",
            mib(report.unapplied_bytes)
        );
    }
    write_changes(&mut out, &report.changes);
    Some(out)
}

/// One line per change: the entry, old → new or what it kept, and why.
pub(crate) fn write_changes(out: &mut String, changes: &[Change]) {
    for change in changes {
        let _ = write!(out, "\n  {}", change.entry.id);
        if let Some(collection) = change.entry.scope.collection() {
            let _ = write!(out, " {collection}");
        }
        if change.cleared {
            let _ = write!(out, " cleared, kept at {}", mib(change.from_bytes));
        } else if change.to_bytes == change.from_bytes {
            let _ = write!(out, " kept at {}", mib(change.from_bytes));
        } else {
            let _ = write!(
                out,
                " {} → {}",
                mib(change.from_bytes),
                mib(change.to_bytes)
            );
        }
        let _ = write!(out, " ({}", change.reason);
        match change.held {
            None => {}
            // The reason, the plan's hold, says why.
            Some(Held::Warm | Held::InPlace) => {
                let _ = write!(out, "; toward {}", mib(change.target_bytes));
            }
            Some(Held::Refused) => {
                let _ = write!(
                    out,
                    "; toward {}: its resize stopped short",
                    mib(change.target_bytes)
                );
            }
            Some(Held::Gone) => {
                let _ = write!(
                    out,
                    "; toward {}: its owner is gone",
                    mib(change.target_bytes)
                );
            }
        }
        out.push(')');
    }
}

/// The plan of `rows` for `collections`, its total from `configured_mb`
/// and `reading`, as `report` mode shows it.
#[cfg(test)]
pub(crate) fn report(
    configured_mb: Option<u64>,
    reading: &detect::Reading,
    rows: &[Row],
    collections: &HashMap<String, CollectionConfig>,
    baseline: Baseline,
) -> Report {
    report_for(
        MemoryMode::Report,
        configured_mb,
        reading,
        rows,
        collections,
        baseline,
    )
}

/// [`report`] in `mode`: in `auto`, `plan` is what applying it can do now
/// and `ideal` the plan it holds back from.
pub(crate) fn report_for(
    mode: MemoryMode,
    configured_mb: Option<u64>,
    reading: &detect::Reading,
    rows: &[Row],
    collections: &HashMap<String, CollectionConfig>,
    baseline: Baseline,
) -> Report {
    let total = detect::total(configured_mb, reading);
    let plan_of = |total: &Total, applying: bool| {
        grant::plan(&Inputs::of_rows(
            total.bytes,
            collections.len() as u64,
            baseline,
            rows,
            |row| unreachable(row, collections),
            applying,
        ))
    };
    let ideal = total.as_ref().map(|total| plan_of(total, false));
    let (plan, ideal) = match (mode, &total) {
        (MemoryMode::Auto, Some(total)) => (Some(plan_of(total, true)), ideal),
        _ => (ideal, None),
    };
    Report {
        total,
        low_bytes: reading.low_bytes,
        plan,
        ideal,
        mode,
        changes: Vec::new(),
        unapplied_bytes: 0,
    }
}

/// The memory outside the caches: measured from resident memory, jemalloc
/// and the store gauges where `/metrics` reads them (RSS on Linux),
/// estimated elsewhere.
fn baseline(memory: &MemoryReading) -> Baseline {
    let read = |name: &str| {
        memory
            .0
            .iter()
            .find(|(n, _)| *n == name)
            .and_then(|(_, v)| *v)
    };
    match (
        read("process_resident_memory_bytes"),
        read("jemalloc_resident_bytes"),
    ) {
        (Some(resident), Some(jemalloc)) => Baseline::Measured {
            outside_bytes: resident.saturating_sub(jemalloc),
            store_bytes: store_bytes(),
        },
        _ => Baseline::Estimated,
    }
}

/// The store gauges summed, as `/metrics` last set them.
fn store_bytes() -> u64 {
    crate::admin::REGISTRY
        .gather()
        .iter()
        .filter(|family| STORE_FAMILIES.contains(&family.name()))
        .flat_map(|family| family.get_metric())
        .map(|metric| metric.get_gauge().get_value().max(0.0) as u64)
        .fold(0u64, u64::saturating_add)
}

/// Whether a GRIB source reads local files, through the page cache: its
/// message cache would hold nothing a read needs.
fn local_grib(collection: &CollectionConfig) -> bool {
    collection.grib.as_ref().is_some_and(|grib| {
        grib.endpoint.is_none()
            && grib.azure.is_none()
            && grib.data_path.as_deref().is_none_or(|path| {
                let lower = path.to_ascii_lowercase();
                !["s3://", "http://", "https://"]
                    .iter()
                    .any(|scheme| lower.starts_with(scheme))
            })
    })
}

/// Why no collection of `collections` can reach `row`'s cache or budget,
/// when none can (rule 2 of the plan).
pub(crate) fn unreachable(
    row: &Row,
    collections: &HashMap<String, CollectionConfig>,
) -> Option<String> {
    let entry = &row.entry;
    let none = |why: &str, reaches: &dyn Fn(&CollectionConfig) -> bool| {
        (!collections.values().any(reaches)).then(|| why.to_string())
    };
    let serves = |c: &CollectionConfig, apis: &[&str]| c.apis.iter().any(|a| apis.contains(&&**a));
    // Built empty for its collection on purpose: a local GeoTIFF's tile
    // cache, a plain Zarr store's decoded-chunk cache.
    if entry.kind == Kind::Cache
        && entry.source == SizeSource::Constant
        && row.usage.capacity_bytes == 0
    {
        return Some("built empty for its source".into());
    }
    // An engine the config no longer has, still held by its poll task or
    // a request in flight.
    if let Some(id) = entry.scope.collection() {
        if !collections.contains_key(id) {
            return Some("its collection is no longer configured".into());
        }
    }
    match (entry.id, &entry.scope) {
        ("grib_message_cache", Scope::Source { id, .. }) => collections
            .get(id)
            .is_some_and(local_grib)
            .then(|| "a local source reads through the page cache".into()),
        ("tiles3d_content_cache" | "pvol_voxel_grid_cache", _) => {
            none("no 3dtiles collection", &|c| serves(c, &["3dtiles"]))
        }
        ("metatile_cache", _) => none("no wms collection", &|c| serves(c, &["wms"])),
        ("rendered_cache" | "solid_image_cache", _) => none("no map collection", &|c| {
            serves(c, &["wms", "maps", "tiles"])
        }),
        ("render_budget", _) => none("no map or 3dtiles collection", &|c| {
            serves(c, &["wms", "maps", "tiles", "3dtiles"])
        }),
        ("vector_tile_cache", _) => none("no vector tile collection", &|c| {
            serves(c, &["tiles"]) && serves(c, &["features"])
        }),
        ("station_frame_cache", _) => none("no station symbol layer", &|c| {
            matches!(c.engine_type.as_str(), "csv" | "bufr") && serves(c, &["wms", "maps", "tiles"])
        }),
        ("edr_response", _) => none("no edr collection", &|c| serves(c, &["edr"])),
        ("features_response", _) => none("no features collection", &|c| serves(c, &["features"])),
        (_, Scope::Engine(engine)) => none(&format!("no {engine} collection"), &|c| {
            c.engine_type == *engine
        }),
        _ => None,
    }
}

/// The plan's header for `/admin/cache-plan`: the total and its source,
/// the reserves, the pool and the sums it was fitted with; `null` without
/// a total.
pub(crate) fn header_json(report: &Report) -> Value {
    let (Some(total), Some(plan)) = (&report.total, &report.plan) else {
        return Value::Null;
    };
    let r = &plan.reserves;
    json!({
        "total_bytes": total.bytes,
        "total_source": total.source.to_string(),
        "cgroup_low_bytes": report.low_bytes,
        "reserves": {
            "outside_bytes": r.outside_bytes,
            "heap_bytes": r.heap_bytes,
            "baseline": if r.measured { "measured" } else { "estimated" },
            "render_budget_bytes": r.render_bytes,
            "read_budget_bytes": r.read_bytes,
            "read_budget": r.read_budget,
            "slack_bytes": r.slack_bytes,
        },
        "pool_bytes": plan.pool_bytes,
        "expected_bytes": plan.expected_bytes,
        "demand_bytes": plan.demand_bytes,
        "floor_bytes": plan.floor_bytes,
        "pinned_bytes": plan.pinned_bytes,
        "shortfall_bytes": plan.shortfall_bytes,
        "cut": plan.cut,
        "mode": report.mode.as_str(),
        "changes": report.changes.iter().map(change_json).collect::<Vec<_>>(),
        "unapplied_bytes": report.unapplied_bytes,
    })
}

/// A size [`apply`] changed or meant to, for `/admin/cache-plan`.
pub(crate) fn change_json(change: &Change) -> Value {
    json!({
        "id": change.entry.id,
        "kind": change.entry.kind.as_str(),
        "collection": change.entry.scope.collection(),
        "from_bytes": change.from_bytes,
        "to_bytes": change.to_bytes,
        "target_bytes": change.target_bytes,
        "reason": change.reason,
        "held": change.held.map(|held| match held {
            Held::Warm => "warm",
            Held::InPlace => "in place",
            Held::Refused => "refused",
            Held::Gone => "gone",
        }),
        "cleared": change.cleared,
    })
}

/// The grant of `row`'s entry in `report`.
pub(crate) fn grant<'a>(report: Option<&'a Report>, row: &Row) -> Option<&'a Grant> {
    report?.plan.as_ref()?.grant(&row.entry)
}

/// The log block's line on the total, the reserves and the pool.
pub(crate) fn header_line(report: &Report) -> String {
    let (Some(total), Some(plan)) = (&report.total, &report.plan) else {
        return "memory total unknown: set [memory] total_mb for a plan".into();
    };
    let r = &plan.reserves;
    let mut line = format!(
        "memory total {} ({}): {} outside the caches ({}), render budget {}, read budget {}",
        gib(total.bytes),
        total.source,
        gib(r.baseline_bytes()),
        if r.measured { "measured" } else { "estimated" },
        gib(r.render_bytes),
        gib(r.read_bytes),
    );
    if let Some(budget) = r.read_budget {
        let _ = write!(line, " ({budget})");
    }
    let _ = write!(
        line,
        ", slack {}; caches share {}, expect {} (demand {}, floors {}, pins {})",
        gib(r.slack_bytes),
        gib(plan.pool_bytes),
        gib(plan.expected_bytes),
        gib(plan.demand_bytes),
        gib(plan.floor_bytes),
        gib(plan.pinned_bytes),
    );
    if let Some(low) = report.low_bytes {
        let _ = write!(line, "; cgroup memory.low {} (not a limit)", gib(low));
    }
    line.push_str(match report.mode {
        MemoryMode::Report => ". A report: no size is changed",
        MemoryMode::Auto => ". [memory] mode = \"auto\": applied to what no setting pins",
    });
    line
}

/// A log line's suffix: its planned size and why.
pub(crate) fn line_suffix(grant: &Grant) -> String {
    format!(", planned {} ({})", mib(grant.bytes), grant.reason)
}

/// The most collections the WARN block names by their demand.
const LARGEST_DEMANDS: usize = 5;

/// The WARN block of a plan that cuts caches or falls short: the total and
/// its source, the sums, each cache and budget cut (configured → planned),
/// and the collections with the largest demand. `None` when it fits.
pub(crate) fn warn_block(report: &Report, rows: &[Row]) -> Option<String> {
    let (total, plan) = (report.total.as_ref()?, report.plan.as_ref()?);
    let floors = plan
        .caches
        .iter()
        .chain(&plan.budgets)
        .any(|g| g.reason == Reason::Floor);
    if !plan.cut && !floors && plan.shortfall_bytes == 0 {
        return None;
    }
    let mut out = format!(
        "Memory plan: a total of {} ({}) does not hold every cache and budget at its size \
         today: demand {}, floors {}, pins {}",
        gib(total.bytes),
        total.source,
        gib(plan.demand_bytes),
        gib(plan.floor_bytes),
        gib(plan.pinned_bytes),
    );
    if plan.shortfall_bytes > 0 {
        let _ = write!(
            out,
            ", short by {} even with those cut to their floors",
            gib(plan.shortfall_bytes)
        );
    }
    if report.unapplied_bytes > 0 {
        let _ = write!(
            out,
            "; {} of what caches hold is above the plan until they can shrink further, warm \
             ones a quarter per reload",
            gib(report.unapplied_bytes)
        );
    }
    if matches!(total.source, detect::Source::Host { .. }) {
        out.push_str(
            ". No memory limit was found, so the total is a share of the host's memory: set \
             [memory] total_mb to the memory this server may use",
        );
    }
    for g in plan.caches.iter().chain(&plan.budgets) {
        if matches!(g.reason, Reason::Cut(_) | Reason::Floor) && g.bytes < g.capacity_bytes {
            let _ = write!(out, "\n  {}", g.entry.id);
            if let Some(collection) = g.entry.scope.collection() {
                let _ = write!(out, " {collection}");
            }
            let _ = write!(
                out,
                " {} → {} ({})",
                mib(g.capacity_bytes),
                mib(g.bytes),
                g.reason
            );
        }
    }
    let mut demands: HashMap<&str, u64> = HashMap::new();
    for row in rows {
        for (collection, part) in row.demand.iter().flat_map(|d| &d.parts) {
            *demands.entry(collection).or_default() += part.bytes;
        }
    }
    let mut demands: Vec<(&str, u64)> = demands.into_iter().filter(|(_, b)| *b > 0).collect();
    demands.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    if !demands.is_empty() {
        out.push_str("\n  largest demand:");
        for (i, (collection, bytes)) in demands.iter().take(LARGEST_DEMANDS).enumerate() {
            let _ = write!(
                out,
                "{} {collection} {}",
                if i == 0 { "" } else { "," },
                mib(*bytes)
            );
        }
    }
    out.push_str(match report.mode {
        MemoryMode::Report => {
            "\n  A report: no size is changed. [memory] total_mb sets the total; a pinned size \
             is kept"
        }
        MemoryMode::Auto => {
            "\n  [memory] mode = \"auto\" applies these sizes, a warm cache shrinking by at most \
             25 % at once. [memory] total_mb sets the total; a pinned size is kept"
        }
    });
    Some(out)
}

/// The total last warned about.
static WARNED: Mutex<Option<Total>> = Mutex::new(None);

/// Log `report`'s WARNs: the total's, when it changed, and its cut block.
pub(crate) fn log_warnings(report: &Report, rows: &[Row]) {
    let mut warned = WARNED.lock().unwrap_or_else(|e| e.into_inner());
    if warned.as_ref() != report.total.as_ref() {
        match &report.total {
            Some(total) => total.warnings.iter().for_each(|w| warn!("{w}")),
            None => warn!(
                "The memory this server may use is unknown: set [memory] total_mb for a \
                 memory plan"
            ),
        }
        warned.clone_from(&report.total);
    }
    if let Some(block) = warn_block(report, rows) {
        warn!("{block}");
    }
    *CUT_LOGGED.lock().unwrap_or_else(|e| e.into_inner()) = Some(cut_of(report));
}

/// What a plan cuts or falls short by, coarsely: whether it falls short,
/// and which caches and budgets it cuts. The re-plan tick logs the WARN
/// block only when this changes, not every 5 minutes (#1315).
type Cut = (bool, Vec<(&'static str, Option<String>)>);

/// The cut [`log_warnings`] or [`log_new_warnings`] last logged.
static CUT_LOGGED: Mutex<Option<Cut>> = Mutex::new(None);

fn cut_of(report: &Report) -> Cut {
    let Some(plan) = report.plan.as_ref() else {
        return (false, Vec::new());
    };
    let cut = plan
        .caches
        .iter()
        .chain(&plan.budgets)
        .filter(|g| {
            matches!(g.reason, Reason::Cut(_) | Reason::Floor) && g.bytes < g.capacity_bytes
        })
        .map(|g| (g.entry.id, g.entry.scope.collection().map(str::to_string)))
        .collect();
    (plan.shortfall_bytes > 0, cut)
}

/// [`log_warnings`]' cut block for the re-plan tick: logged only when the
/// plan now cuts other caches, or starts or stops falling short, than the
/// block last logged said.
pub(crate) fn log_new_warnings(report: &Report, rows: &[Row]) {
    let cut = cut_of(report);
    let mut logged = CUT_LOGGED.lock().unwrap_or_else(|e| e.into_inner());
    if logged.as_ref() == Some(&cut) {
        return;
    }
    if let Some(block) = warn_block(report, rows) {
        warn!("{block}");
    }
    *logged = Some(cut);
}

static PLAN_TOTAL: LazyLock<IntGauge> = LazyLock::new(|| {
    gauge(
        "memory_plan_total_bytes",
        "The memory the plan fits every cache and budget into: [memory] total_mb, else 80 % of \
         a cgroup limit, else the smaller of 50 % of MemTotal and 80 % of MemAvailable at boot. \
         0 when unknown",
    )
});

static PLAN_POOL: LazyLock<IntGauge> = LazyLock::new(|| {
    gauge(
        "memory_plan_pool_bytes",
        "What the caches share of memory_plan_total_bytes after the reserves: memory outside \
         the caches, the render budget, the largest read budget and allocator slack",
    )
});

static PLAN_SHORTFALL: LazyLock<IntGauge> = LazyLock::new(|| {
    gauge(
        "memory_plan_shortfall_bytes",
        "How much more memory the plan needs with its pins kept and every other cache and \
         budget cut to its floor; 0 when it fits",
    )
});

static PLAN_UNAPPLIED: LazyLock<IntGauge> = LazyLock::new(|| {
    gauge(
        "memory_plan_unapplied_bytes",
        "In [memory] mode = \"auto\", the capacity above the memory plan that applying it \
         could not take away yet: warm caches giving up a quarter of what they hold per \
         reload, shrinks that stop in place. The plan fits the rest around it, its shortfall \
         counting what does not fit; 0 in report mode",
    )
});

static CACHE_PLANNED: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    crate::admin::per_collection(
        IntGaugeVec::new(
            Opts::new(
                "cache_planned_bytes",
                "The size the memory plan gives each cache and admission budget of \
                 /admin/cache-plan, labelled as cache_size_source is. In [memory] mode = \
                 \"auto\" an entry no setting pins takes it (cache_size_source plan:auto), a \
                 warm cache at most a quarter smaller at once; in report mode the configured \
                 size is unchanged",
            ),
            &["cache", "collection"],
        )
        .unwrap(),
    )
});

fn gauge(name: &str, help: &str) -> IntGauge {
    let gauge = IntGauge::new(name, help).unwrap();
    crate::admin::REGISTRY
        .register(Box::new(gauge.clone()))
        .unwrap();
    gauge
}

fn clamp(bytes: u64) -> i64 {
    bytes.min(i64::MAX as u64) as i64
}

/// Set the plan gauges from the last report, per `/metrics` scrape.
pub(crate) fn update_gauges() {
    let report = last();
    let plan = report.as_ref().and_then(|r| r.plan.as_ref());
    let total = report.as_ref().and_then(|r| r.total.as_ref());
    PLAN_TOTAL.set(clamp(total.map_or(0, |t| t.bytes)));
    PLAN_POOL.set(clamp(plan.map_or(0, |p| p.pool_bytes)));
    PLAN_SHORTFALL.set(clamp(plan.map_or(0, |p| p.shortfall_bytes)));
    PLAN_UNAPPLIED.set(clamp(report.as_ref().map_or(0, |r| r.unapplied_bytes)));
    CACHE_PLANNED.reset();
    for g in plan.iter().flat_map(|p| p.caches.iter().chain(&p.budgets)) {
        let collection = g.entry.scope.collection().unwrap_or("");
        CACHE_PLANNED
            .with_label_values(&[g.entry.id, collection])
            .set(clamp(g.bytes));
    }
}

#[cfg(test)]
mod tests;
