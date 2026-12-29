mod admin;
mod auto;
mod cache_plan;
mod colormaps;
mod delivery_delay;
mod fd_limit;
mod governor;
#[cfg(not(target_env = "msvc"))]
mod jemalloc;
mod listener;
mod memory_caches;
mod memory_plan;
mod poll_loops;
mod preview;
mod robots;
mod sld;
mod startup;
mod watcher;

use std::sync::{Arc, OnceLock, RwLock};

/// jemalloc as the global allocator (#493). The default glibc malloc
/// fragments badly under this workload — many threads cycling 1–32 MB
/// decode/render buffers interleaved with long-lived byte-bounded cache
/// entries pins nearly every 64 MB arena heap: prod reached a ~52 GB
/// anonymous footprint holding only ~16 GiB of live cache (~3× retention).
/// jemalloc's size-classed extents and dirty-page decay return freed memory
/// to the OS instead. Allocator stats are exported on `/metrics` as the
/// `jemalloc_*` gauges (see `admin.rs`) to watch the multiplier in prod.
/// `jemalloc::configure` turns on background purging at startup (#1310).
#[cfg(not(target_env = "msvc"))]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

/// Dedicated multi-thread runtime for background collection poll loops.
///
/// Poll/scan loops do blocking I/O via `ds_storage::DataStore`, which parks the
/// calling worker thread (`block_in_place`) for the whole network round-trip.
/// Running them on the main request-serving runtime lets a slow/heavy poll
/// (e.g. a GRIB new-run probe doing dozens of sequential byte-range reads)
/// starve the worker pool and spike WMS latency for every collection (#221).
/// Isolating polls on their own runtime keeps that blocking off the request
/// path. `block_in_place` works here because this is a multi-thread runtime;
/// it panics only in current-thread execution or a `LocalSet`, not on a
/// `spawn_blocking` thread (Critical Rule 7). The poll bodies call `ds-storage`
/// through the ambient runtime handle, which Rule 7 keeps to runtime workers
/// (a `spawn_blocking` worker must use the explicit-runtime APIs, `get_on`),
/// so the sync scans run as tasks on this runtime rather than inside
/// `spawn_blocking`.
///
/// The runtime lives in a `OnceLock` for the whole process. On exit it is
/// leaked (statics are not dropped), so poll tasks are aborted rather than
/// drained — which is safe here: a poll only reads the (read-only) data store
/// and swaps an in-memory `ArcSwap` catalog atomically, so an aborted scan
/// leaves no partial or corrupt state and the catalog is simply rebuilt on the
/// next start. Poll loops also observe the per-engine shutdown watch channel
/// and exit their `select!` cleanly when signalled before exit.
///
/// `worker_threads(4)` gives headroom so several collections polling at once
/// (or a reload spawning fresh loops while old scans are still blocked) don't
/// serialise on too few threads; `block_in_place` additionally lets Tokio spin
/// up temporary replacement workers while a poll blocks.
pub(crate) fn poll_runtime() -> &'static tokio::runtime::Handle {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .thread_name("mc-poll")
            .enable_all()
            .build()
            .expect("failed to build background poll runtime")
    })
    .handle()
}

use arc_swap::ArcSwap;
use axum::routing::{get, post};
use axum::Router;
use tokio::signal;
use tower::Layer;
use tower_http::normalize_path::NormalizePathLayer;
use tracing::{error, info};
use tracing_subscriber::EnvFilter;

use admin::{AdminState, ServerState};

/// Initialize tracing based on the `LOG_FORMAT` env var.
///
/// * `LOG_FORMAT=json` — newline-delimited JSON, one object per event.
///   Use this in production so Alloy / Promtail / Loki can parse fields
///   without regex stages.
/// * anything else (or unset) — human-readable ANSI output for dev.
///
/// Filter is controlled by `RUST_LOG` (defaults to `info`).
fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let format = std::env::var("LOG_FORMAT").unwrap_or_default();
    if format.eq_ignore_ascii_case("json") {
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .json()
            .flatten_event(true)
            .with_current_span(true)
            .with_span_list(false)
            .init();
    } else {
        tracing_subscriber::fmt().with_env_filter(filter).init();
    }
}

/// Parsed command-line flags.
struct CliArgs {
    /// Optional allowlist of collection IDs to load. When present, only
    /// collections whose `id` matches one of these values are instantiated;
    /// all others are silently skipped. Useful for smoke-testing a single
    /// collection without editing `config.toml`.
    collections: Option<Vec<String>>,
    /// Override `[server].host`. Takes priority over config.
    host: Option<String>,
    /// Override `[server].port`. Takes priority over config. When neither this
    /// nor a config file is present, the binary auto-scans for a free port
    /// starting at the default (8000).
    port: Option<u16>,
    /// Override `[server].ops_listen`. Takes priority over config.
    ops_listen: Option<String>,
    /// Path to the config file. Takes priority over the `CONFIG_PATH` env var
    /// and the `./config.toml` default. A path given here that does not exist
    /// is a hard error (unlike the default path, which falls back to built-in
    /// defaults when absent).
    config: Option<String>,
    /// Directories to auto-discover collections from (`--auto-collections`,
    /// repeatable). Each is scanned and turned into synthesized collections
    /// (#411); the results are merged with any config-file collections and
    /// validated together.
    auto_collections: Vec<String>,
}

/// Very small hand-rolled argv parser — the server only has a handful of
/// flags, so pulling in clap would be overkill.
///
/// Supported forms (each flag also accepts the `--flag=value` spelling):
///   --collections id1,id2
///   --host 0.0.0.0
///   --port 8011
///   --ops-listen 127.0.0.1:9000
///   --config /etc/meteocore/config.toml
///   -h / --help
fn parse_cli_args() -> CliArgs {
    let mut collections: Option<Vec<String>> = None;
    let mut host: Option<String> = None;
    let mut port: Option<u16> = None;
    let mut ops_listen: Option<String> = None;
    let mut config: Option<String> = None;
    let mut auto_collections: Vec<String> = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                eprintln!(
                    "Usage: server [OPTIONS]\n\
                     \n\
                     Options:\n  \
                       --collections <id1,id2,...>   Only load collections with these IDs\n  \
                       --host <HOST>                 Bind host (overrides [server].host)\n  \
                       --port <PORT>                 Bind port (overrides [server].port)\n  \
                       --ops-listen <IP:PORT>        Serve /metrics there, not on the public port\n                                \
                                 (overrides [server].ops_listen)\n  \
                       --config <PATH>               Config file path (overrides CONFIG_PATH)\n  \
                       --auto-collections <DIR>      Auto-discover collections from a directory\n                                \
                                 (repeatable; zarr/grib/querydata/csv/geojson)\n  \
                       -h, --help                    Show this help\n\
                     \n\
                     With no config file and no --port, the server binds localhost\n  \
                     and auto-selects the first free port at or above 8000.\n\
                     \n\
                     Environment:\n  \
                       CONFIG_PATH    Path to config.toml (default: ./config.toml; --config wins)\n  \
                       BASE_URL       External base URL for links (wins over --host/--port)\n  \
                       LOG_FORMAT     'json' for structured logs (default: human-readable)\n  \
                       RUST_LOG       Log filter (default: info)\n  \
                       ADMIN_TOKEN    Bearer token for admin endpoints"
                );
                std::process::exit(0);
            }
            "--collections" => {
                let Some(list) = args.next() else {
                    eprintln!("error: --collections requires a value");
                    std::process::exit(2);
                };
                collections = Some(parse_collection_list(&list));
            }
            s if s.starts_with("--collections=") => {
                let list = &s["--collections=".len()..];
                collections = Some(parse_collection_list(list));
            }
            "--host" => {
                let Some(value) = args.next() else {
                    eprintln!("error: --host requires a value");
                    std::process::exit(2);
                };
                host = Some(value);
            }
            s if s.starts_with("--host=") => {
                host = Some(s["--host=".len()..].to_string());
            }
            "--port" => {
                let Some(value) = args.next() else {
                    eprintln!("error: --port requires a value");
                    std::process::exit(2);
                };
                port = Some(parse_port(&value));
            }
            s if s.starts_with("--port=") => {
                port = Some(parse_port(&s["--port=".len()..]));
            }
            "--ops-listen" => {
                let Some(value) = args.next() else {
                    eprintln!("error: --ops-listen requires a value");
                    std::process::exit(2);
                };
                ops_listen = Some(value);
            }
            s if s.starts_with("--ops-listen=") => {
                ops_listen = Some(s["--ops-listen=".len()..].to_string());
            }
            "--config" => {
                let Some(value) = args.next() else {
                    eprintln!("error: --config requires a value");
                    std::process::exit(2);
                };
                config = Some(value);
            }
            s if s.starts_with("--config=") => {
                config = Some(s["--config=".len()..].to_string());
            }
            "--auto-collections" => {
                let Some(value) = args.next() else {
                    eprintln!("error: --auto-collections requires a directory");
                    std::process::exit(2);
                };
                auto_collections.push(value);
            }
            s if s.starts_with("--auto-collections=") => {
                auto_collections.push(s["--auto-collections=".len()..].to_string());
            }
            other => {
                eprintln!("error: unknown argument '{other}' (try --help)");
                std::process::exit(2);
            }
        }
    }
    CliArgs {
        collections,
        host,
        port,
        ops_listen,
        config,
        auto_collections,
    }
}

/// Parse a `--port` value, exiting with code 2 on anything that isn't a valid
/// TCP port (1..=65535). `u16::from_str` already rejects negatives and values
/// above 65535; we additionally reject 0 (not a bindable listen port).
fn parse_port(s: &str) -> u16 {
    match s.trim().parse::<u16>() {
        Ok(p) if p > 0 => p,
        _ => {
            eprintln!("error: --port must be a number in 1..=65535 (got '{s}')");
            std::process::exit(2);
        }
    }
}

/// Number of consecutive ports to try when auto-selecting a free one.
const AUTO_PORT_SCAN: u16 = 100;

/// Bind `host` on the first free port at or above `start`, scanning up to
/// [`AUTO_PORT_SCAN`] ports. Returns the listener and the address it bound.
///
/// Only "address in use" advances to the next port; any other bind error
/// (permission denied, unresolvable host, …) won't be fixed by trying another
/// port, so it stops and returns `None`.
async fn bind_auto_port(host: &str, start: u16) -> Option<(tokio::net::TcpListener, String)> {
    for offset in 0..AUTO_PORT_SCAN {
        let port = start.checked_add(offset)?;
        let addr = format!("{host}:{port}");
        match tokio::net::TcpListener::bind(&addr).await {
            Ok(listener) => return Some((listener, addr)),
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
                tracing::debug!("Port {port} in use, trying next");
            }
            Err(e) => {
                tracing::error!("Failed to bind {addr}: {e}");
                return None;
            }
        }
    }
    None
}

fn parse_collection_list(s: &str) -> Vec<String> {
    s.split(',')
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .collect()
}

fn main() {
    // `process_start_time_seconds` (#1307).
    admin::record_process_start();
    // Before logging starts, so `--help` and argument errors print only
    // their own text.
    let cli = parse_cli_args();
    init_tracing();
    // Before any engine opens the local files it keeps open.
    fd_limit::raise();
    // Before any runtime starts its worker threads (#1310).
    #[cfg(not(target_env = "msvc"))]
    jemalloc::configure();

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("failed to build request runtime")
        .block_on(serve(cli));
}

async fn serve(cli: CliArgs) {
    // Resolve the config path: --config flag > CONFIG_PATH env > ./config.toml.
    let config_path = cli
        .config
        .clone()
        .or_else(|| std::env::var("CONFIG_PATH").ok())
        .unwrap_or_else(|| "config.toml".to_string());

    // Whether a config file is actually present drives the no-config boot path
    // (built-in defaults + auto-port) and whether an all-failed load is fatal.
    let config_present = std::path::Path::new(&config_path).exists();

    let (mut config, config_warnings) = if config_present {
        match ds_core::config::ServerConfig::from_file(&config_path) {
            Ok(result) => result,
            Err(e) => {
                tracing::error!("Failed to load {}: {}", config_path, e);
                std::process::exit(1);
            }
        }
    } else if cli.config.is_some() {
        // An explicitly requested config file that doesn't exist is a hard
        // error — don't silently ignore a typo'd --config path.
        tracing::error!("Config file not found: {}", config_path);
        std::process::exit(1);
    } else {
        // No config file at the default path and none requested: boot from
        // built-in defaults (localhost + auto-selected port). Collections come
        // from --auto-collections, if given (#411); otherwise the server starts
        // empty.
        let source = if cli.auto_collections.is_empty() {
            "no collections"
        } else {
            "collections from --auto-collections"
        };
        tracing::warn!(
            "No config file at '{config_path}'; starting with built-in defaults \
             (localhost, auto-selected port, {source})."
        );
        (
            ds_core::config::ServerConfig::default_for_auto(),
            Vec::new(),
        )
    };
    for warning in &config_warnings {
        tracing::warn!("{warning}");
    }

    // Build the palette registry (built-ins + [[colormaps]] + colormaps_dir)
    // and reject unknown colormap names up front — a typo'd `colormap = "..."`
    // or a broken palette file must fail startup, not silently render viridis.
    let config_dir = std::path::Path::new(&config_path)
        .parent()
        .map(std::path::Path::to_path_buf);
    let palette_registry = match colormaps::build_palette_registry(&config, config_dir.as_deref()) {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("Invalid colormap configuration: {e}");
            std::process::exit(1);
        }
    };
    // Auto-discover collections from any --auto-collections directories (#411)
    // and merge them with the config-file collections. The merged set goes
    // through the same validate() as TOML collections (so duplicate ids across
    // config + auto, or auto + auto, are rejected uniformly).
    if !cli.auto_collections.is_empty() {
        let discovered = auto::scan_roots(&cli.auto_collections);
        info!(
            "--auto-collections: discovered {} collection(s) across {} director(ies)",
            discovered.len(),
            cli.auto_collections.len()
        );
        config.collections.extend(discovered);
        if let Err(e) = config.validate() {
            tracing::error!("Auto-discovered collections failed validation: {e}");
            std::process::exit(1);
        }
    }

    // Colormap-name validation runs AFTER the auto-collections merge so every
    // collection source is checked uniformly (auto configs carry no [wms]
    // block today, but the ordering must not silently exempt them).
    if let Err(e) = admin::validate_style_colormaps(
        &config.collections,
        &config.style_bundles,
        &config.parameter_defaults,
        &palette_registry,
    ) {
        tracing::error!("Invalid style configuration: {e}");
        std::process::exit(1);
    }
    let style_ctx = ds_render::StyleContext::new(palette_registry).with_defaults(
        ds_render::defaults::ParameterDefaults::with_overrides(
            colormaps::config_default_overrides(&config.parameter_defaults),
        ),
    );

    // Apply --collections filter if provided. Unknown IDs are a hard error —
    // typing `--collections noa-gfs` should not silently load nothing.
    if let Some(allow) = &cli.collections {
        let configured: std::collections::HashSet<&str> =
            config.collections.iter().map(|c| c.id.as_str()).collect();
        let unknown: Vec<&str> = allow
            .iter()
            .filter(|id| !configured.contains(id.as_str()))
            .map(|s| s.as_str())
            .collect();
        if !unknown.is_empty() {
            tracing::error!(
                "--collections: unknown collection ID(s) {:?} (known: {:?})",
                unknown,
                configured
            );
            std::process::exit(2);
        }
        let before = config.collections.len();
        config
            .collections
            .retain(|c| allow.iter().any(|id| id == &c.id));
        info!(
            "--collections filter: kept {}/{} collections ({:?})",
            config.collections.len(),
            before,
            allow
        );
    }

    // CLI host/port overrides take priority over config.
    if let Some(host) = &cli.host {
        config.server.host = host.clone();
    }
    if let Some(port) = cli.port {
        config.server.port = port;
    }

    // `/metrics` on an address of its own (#586). A config value was
    // validated at load.
    let ops_listen = match cli.ops_listen.as_deref() {
        Some(address) => Some(address),
        None => {
            admin::init_ops_listen(config.server.ops_listen.clone());
            config.server.ops_listen.as_deref()
        }
    }
    .map(|address| match ds_core::config::parse_ops_listen(address) {
        Ok(address) => address,
        Err(e) => {
            eprintln!("error: --ops-listen {e}");
            std::process::exit(2);
        }
    });

    // The port is "pinned" when it comes from a config file or an explicit
    // --port: bind exactly that, and a conflict is fatal. With neither (the
    // no-config-file boot), auto-scan upward from the default for a free port.
    let port_pinned = config_present || cli.port.is_some();

    // Bind the listen socket before loading collections: engine
    // construction runs synchronous S3/disk scans that can take
    // minutes, so a port conflict must fail fast rather than after
    // that whole load. The listener is held until `listener::serve`.
    let host = config.server.host.clone();
    let (listener, addr) = if port_pinned {
        let addr = format!("{host}:{}", config.server.port);
        match tokio::net::TcpListener::bind(&addr).await {
            Ok(listener) => (listener, addr),
            Err(e) => {
                tracing::error!("Failed to bind {addr}: {e}");
                std::process::exit(1);
            }
        }
    } else {
        match bind_auto_port(&host, config.server.port).await {
            Some(bound) => bound,
            None => {
                tracing::error!(
                    "Failed to find a free port for {host} starting at {} (tried {AUTO_PORT_SCAN})",
                    config.server.port
                );
                std::process::exit(1);
            }
        }
    };
    // Reflect the actually-bound port back into config so base_url() and any
    // downstream use see the real value (the auto-scan may have moved it). A
    // just-bound listener always has a local address (plain getsockname), but
    // don't swallow the impossible case: a wrong write-back would make
    // base_url()/logs/reload silently report the wrong port.
    config.server.port = listener
        .local_addr()
        .expect("bound TcpListener must have a local address")
        .port();

    let base_url = config.server.base_url();
    info!("Base URL: {base_url}");
    info!("Socket bound to {addr}");
    // Fails as fast as the public port: without it nothing serves /metrics.
    let ops_listener = match ops_listen {
        Some(address) => match tokio::net::TcpListener::bind(address).await {
            Ok(listener) => {
                let address = listener.local_addr().unwrap_or(address);
                info!("Serving /metrics and /health on {address}, /metrics there only");
                Some(listener)
            }
            Err(e) => {
                tracing::error!("Failed to bind the operations listener {address}: {e}");
                std::process::exit(1);
            }
        },
        None => None,
    };

    // Must precede the first load_collections, which sizes the render slots.
    if let Err(e) = admin::init_render_concurrency(config.server.render_concurrency) {
        tracing::error!("{e}");
        std::process::exit(1);
    }
    // The memory plan's facts (#1312), before loading takes any of the
    // memory available at boot.
    memory_plan::read_at_boot();
    // `[memory.caches]` (#1313), before the collections load: the caches
    // and budgets they build are built at their keys' sizes. An unknown key
    // fails the boot.
    let cache_settings = match memory_caches::CacheSettings::of(&config) {
        Ok(settings) => settings,
        Err(e) => {
            tracing::error!("Invalid memory configuration: {e}");
            std::process::exit(1);
        }
    };
    memory_caches::log_warnings(&config, &cache_settings);
    memory_caches::apply(
        &cache_settings,
        memory_plan::plans_sizes(
            config.memory.as_ref().map(|m| m.mode).unwrap_or_default(),
            config.memory.as_ref().and_then(|m| m.total_mb),
        ),
    );
    // Likewise: engines restore their snapshots from it while being built.
    admin::init_state_store(
        config
            .server
            .state_dir_path(std::path::Path::new(&config_path)),
    );

    // The render output caches: `[memory.caches]`, else `[server]`, else
    // the deprecated `[wms]` fallback over the effective collections
    // (#1028, #1313), whose warnings `log_warnings` logged.
    let render_cache_sizes = memory_caches::RenderCacheSizes::of(&config, &cache_settings);
    // Keys a style entry does not know load, but are reported (#1378).
    for warning in config.style_key_warnings() {
        tracing::warn!("{warning}");
    }
    // As are remote sources read over plain http (#1613).
    for warning in config.plain_http_warnings() {
        tracing::warn!("{warning}");
    }

    // The WCMP2 records WIS2-fed collections learn (#1356): one registry
    // for the process, which every load and engine shares.
    let learned_records = Arc::new(ds_core::discovery::LearnedRecords::default());
    let style_fingerprint = colormaps::style_config_fingerprint(&config, config_dir.as_deref());
    // The registries start empty, over the render caches every collection's
    // load then registers with (#317): the server serves at once, and each
    // collection joins them when built (`startup`).
    let result = admin::load_collections(
        &style_ctx,
        &[],
        &config.style_bundles,
        &base_url,
        config.server.trust_proxy_headers,
        &config.discovery(learned_records.clone()),
        render_cache_sizes.clone(),
        admin::ReusableCaches::default(),
        admin::EngineReuse::default(),
    );

    // Build swappable state
    let edr_swap = Arc::new(ArcSwap::from_pointee(result.edr_state));
    let features_swap = Arc::new(ArcSwap::from_pointee(result.features_state));
    let wms_swap = Arc::new(ArcSwap::from_pointee(result.wms_state));
    let maps_swap = Arc::new(ArcSwap::from_pointee(result.maps_state));
    let tiles_swap = Arc::new(ArcSwap::from_pointee(result.tiles_state));
    let tiles_3d_swap = Arc::new(ArcSwap::from_pointee(result.tiles_3d_state));
    let served_by_swap = Arc::new(ArcSwap::from_pointee(result.served_by));

    // MCP (#605 follow-up): served only when configured AND a token resolves.
    // ServerConfig::validate already rejected enabled-without-token, so an
    // unauthenticated /mcp cannot be reached from here.
    let mcp_wiring = config.mcp.as_ref().filter(|m| m.enabled).and_then(|m| {
        // validate() already proved this resolves, but it read the env
        // independently — so re-check rather than let `unwrap_or_default()`
        // install an empty token that an empty `Bearer ` would match.
        let token = std::env::var(&m.token_env).unwrap_or_default();
        if token.trim().is_empty() {
            error!(
                "MCP not enabled: ${} is unset or empty at wiring time",
                m.token_env
            );
            return None;
        }
        let swap = Arc::new(ArcSwap::from_pointee(admin::mcp_state_from(
            &features_swap.load(),
        )));
        let auth = Arc::new(api_mcp::McpAuth::new(token, m.rate_limit_per_min));
        // rmcp rejects any Host it doesn't recognise (DNS-rebinding
        // protection) and defaults to loopback only — so behind a reverse
        // proxy every request 403s unless the public host is added. Derived
        // from base_url so a correctly-configured deployment just works.
        let hosts = api_mcp::allowed_hosts(&base_url, &m.allowed_hosts);
        info!("MCP accepts Host: {}", hosts.join(", "));
        Some((swap, auth, hosts))
    });

    // Resolve admin token: ADMIN_TOKEN env var takes priority over config;
    // an empty one counts as unset.
    let admin_token = admin::resolve_admin_token(
        std::env::var("ADMIN_TOKEN").ok().as_deref(),
        config.server.admin_token.as_deref(),
    );
    if admin_token.is_some() {
        info!("Admin endpoint authentication enabled");
    } else {
        // Without a token `require_admin_token` refuses every admin request
        // with 403, whatever the bind address.
        info!(
            "Admin endpoints disabled (no ADMIN_TOKEN set): POST /admin/collections/reload \
             and GET /admin/cache-plan answer 403"
        );
    }

    // Resolve the directories to watch (issues #318, #571) before
    // `config_path` is moved into `server_state` below. Config load already
    // validated both dirs (from_file canonicalizes collections_dir; the
    // palette-registry build errors on an unreadable colormaps_dir), so they
    // exist here. Both are resolved once at boot: changing either dir path
    // via config edit + reload does not re-root the watcher.
    let (watch_collections, watch_colormaps) = if config.server.watch_collections_dir {
        let parent = std::path::Path::new(&config_path)
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."));
        let resolve = |what: &str, dir: &str| match parent.join(dir).canonicalize() {
            Ok(p) => Some(p),
            Err(e) => {
                tracing::warn!(
                    "watch_collections_dir: cannot resolve {what} '{dir}': {e} \
                     — auto-reload disabled for it"
                );
                None
            }
        };
        let collections = config
            .server
            .collections_dir
            .as_deref()
            .and_then(|d| resolve("collections_dir", d));
        let colormaps = config
            .server
            .colormaps_dir
            .as_deref()
            .and_then(|d| resolve("colormaps_dir", d));
        if collections.is_none() && colormaps.is_none() {
            tracing::warn!(
                "watch_collections_dir is set but neither collections_dir nor colormaps_dir \
                 is — nothing to watch"
            );
        }
        (collections, colormaps)
    } else {
        (None, None)
    };

    let server_state: AdminState = Arc::new(ServerState {
        edr: edr_swap.clone(),
        features: features_swap.clone(),
        mcp: mcp_wiring.as_ref().map(|(swap, auth, _)| admin::McpWiring {
            state: swap.clone(),
            auth: auth.clone(),
        }),
        wms: wms_swap.clone(),
        maps: maps_swap.clone(),
        tiles: tiles_swap.clone(),
        tiles_3d: tiles_3d_swap.clone(),
        served_by: served_by_swap.clone(),
        accepted_load: RwLock::new(Some(Arc::new(admin::AcceptedLoad::new(
            &config,
            style_ctx,
            style_fingerprint,
            learned_records.clone(),
        )))),
        recovery_shutdown: ds_poll::Shutdown::new(),
        config_path,
        // Every configured collection, `loading` until it is built (#317).
        health: RwLock::new(startup::loading_health(&config.collections)),
        geotiff_engines: RwLock::new(result.geotiff_engines),
        querydata_engines: RwLock::new(result.querydata_engines),
        grib_engines: RwLock::new(result.grib_engines),
        zarr_engines: RwLock::new(result.zarr_engines),
        satellite_engines: RwLock::new(result.satellite_engines),
        netcdf_engines: RwLock::new(result.netcdf_engines),
        netcdf_parameters: RwLock::new(result.netcdf_parameters),
        odim_engines: RwLock::new(result.odim_engines),
        odim_volume_engines: RwLock::new(result.odim_volume_engines),
        pvol_sites: RwLock::new(result.pvol_sites),
        cap_engines: RwLock::new(result.cap_engines),
        bufr_engines: RwLock::new(result.bufr_engines),
        postgis_engines: RwLock::new(result.postgis_engines),
        nowcast_engines: RwLock::new(result.nowcast_engines),
        station_grid_engines: RwLock::new(result.station_grid_engines),
        period_engines: RwLock::new(result.period_engines),
        reload_lock: Default::default(),
        learned_records,
        admin_token,
        admin_failures: admin::admin_failure_budget(),
        style_fingerprint: std::sync::atomic::AtomicU64::new(style_fingerprint),
        // Diff basis + reuse pool for the first incremental reload (#574):
        // the EFFECTIVE startup config (post --collections filter and
        // --auto-collections merge) and the engines built from it.
        last_collections: RwLock::new(
            config
                .collections
                .iter()
                .map(|c| (c.id.clone(), c.clone()))
                .collect(),
        ),
        engine_handles: RwLock::new(result.engines_by_id),
        wind_handles: RwLock::new(result.wind_by_id),
        delivery_delays: Default::default(),
        metrics_body: Default::default(),
        startup: startup::StartupLoad::loading(config.server.startup_readiness_grace_secs),
    });
    admin::update_health_gauges(
        &server_state
            .health
            .read()
            .unwrap_or_else(|e| e.into_inner()),
    );
    // The memory plan (#1306) at boot, before any collection is built:
    // lowering sizes only (#317). Its block is logged once the load settles.
    cache_plan::register_render_caches(&server_state);
    memory_plan::lower_at_boot(&server_state);

    // The server's own loops run from boot (#317). The recovery loop and
    // the governor's re-plan wait for the startup load to settle; the
    // governor's pressure valve does not.
    let recovery_state = server_state.clone();
    poll_runtime().spawn(async move {
        admin::radar_recovery_loop(recovery_state).await;
    });
    // The memory governor (#1315): the re-plan tick and the pressure valve,
    // serialized with reloads like the recovery loop.
    let governor_state = server_state.clone();
    poll_runtime().spawn(async move {
        governor::run(governor_state).await;
    });
    // Each collection's delivery delay (#1389): the first observation of an
    // engine, at boot or once its collection is published, is its baseline.
    let delay_state = server_state.clone();
    poll_runtime().spawn(async move {
        admin::delivery_delay_loop(delay_state).await;
    });

    // Start the config-directory watcher (issues #318, #571) if enabled.
    // Best-effort: a watcher init failure logs and the server runs without
    // auto-reload. A change it sees while the startup load runs is applied
    // once the load settles (#317).
    if watch_collections.is_some() || watch_colormaps.is_some() {
        // Trust-model note: watch-triggered reloads are gated by write access
        // to the watched directories (a local-filesystem control plane), NOT
        // the HTTP `ADMIN_TOKEN` that gates `POST /admin/collections/reload`.
        // Make the asymmetry explicit when both are in play (e.g. a shared/NFS
        // dir).
        if server_state.admin_token.is_some() {
            let dirs: Vec<&str> = [
                watch_collections.as_ref().map(|_| "collections_dir"),
                watch_colormaps.as_ref().map(|_| "colormaps_dir"),
            ]
            .into_iter()
            .flatten()
            .collect();
            tracing::warn!(
                "config-directory watcher is enabled and an admin token is set: \
                 filesystem-triggered reloads do NOT require the token — they are \
                 authorized by write access to {}. Ensure only trusted principals \
                 can write there.",
                dirs.join(" and ")
            );
        }
        let debounce = std::time::Duration::from_millis(config.server.watch_debounce_ms);
        if let Err(e) = watcher::spawn_config_watcher(
            server_state.clone(),
            watch_collections,
            watch_colormaps,
            debounce,
        ) {
            tracing::warn!("Failed to start config-directory watcher: {e}");
        }
    }

    // The startup load (#317), behind the HTTP service: each collection is
    // built on the poll runtime and published once built, under the reload
    // lock for each publish only. Reloads wait for it to settle
    // (`StartupLoad::is_loading`); what ran after the load at boot runs then.
    let configured = config.collections.len();
    let concurrency = config.server.startup_concurrency;
    let load_state = server_state.clone();
    poll_runtime().spawn(async move {
        let state = load_state;
        let _settled = state.startup.settles_on_drop();
        let startup::Settled::Loaded { elapsed } =
            startup::load(state.clone(), startup::loader(), concurrency).await
        else {
            return;
        };
        let health = state
            .health
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let accepted = state
            .accepted_load
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .expect("boot sets the accepted load");
        match startup::verdict(accepted.collections(), &health) {
            startup::Verdict::Serve { loaded } => info!(
                "All collections loaded in {:.1} s: {loaded}/{configured} successfully",
                elapsed.as_secs_f64()
            ),
            startup::Verdict::Empty => tracing::warn!(
                "Serving no collections. The server responds to /health and an empty \
                 /collections; add collections via config + POST /admin/collections/reload."
            ),
            startup::Verdict::RetryRadar => tracing::warn!(
                "Remote radar startup failed; serving with failed health and background retry \
                 (30–300 s). Check endpoint/bucket/credentials if failures persist."
            ),
            startup::Verdict::Exit => {
                tracing::error!(
                    "No collections loaded successfully ({configured} configured). Refusing to \
                     serve an empty server."
                );
                std::process::exit(1);
            }
        }
        // The memory plan (#1306) over every collection, applied as its
        // mode says, under the reload lock as a reload's is.
        let _plan = state.reload_lock.lock().await;
        if state.recovery_shutdown.is_shutdown() {
            return;
        }
        cache_plan::register_render_caches(&state);
        cache_plan::log(&state, cache_plan::Occasion::Boot);
    });

    // The shared OGC API root (#789): Maps, Tiles and Features as building
    // blocks over the per-API services' own state, so reloads reach both
    // surfaces. Block order is field precedence for a collection several
    // blocks describe (api-common CLAUDE.md).
    let shared_api = api_common::shared::SharedApi::new(
        "",
        vec![
            Arc::new(admin::shared_maps_block(
                maps_swap.clone(),
                tiles_swap.clone(),
            )),
            Arc::new(api_tiles::TilesBlock::new(tiles_swap.clone())),
            Arc::new(api_features::FeaturesBlock::new(features_swap.clone())),
        ],
        related_services(ops_listener.is_none()),
    )
    // Its collection pages read what EDR, WMS and 3D Tiles serve of each
    // collection from their registries (#1228).
    .with_services(Arc::new(admin::ServedBySnapshot(served_by_swap)));

    // Public routes get permissive CORS (OGC APIs, health, metrics)
    let mut public = Router::new()
        .merge(api_common::shared::router(shared_api))
        .nest("/edr", api_edr::router(edr_swap.clone()))
        .nest(
            api_common::mounts::FEATURES,
            api_features::router(features_swap.clone()),
        )
        .nest(api_common::mounts::WMS, api_wms::router(wms_swap.clone()))
        .nest(
            api_common::mounts::MAPS,
            api_maps::router(maps_swap.clone()),
        )
        .nest(
            api_common::mounts::TILES,
            api_tiles::router(tiles_swap.clone()),
        )
        .nest(
            api_common::mounts::TILES_3D,
            api_3dtiles::router(tiles_3d_swap.clone()),
        )
        // `/edr/`, `/3dtiles/` and the like need no route of their own:
        // `NormalizePathLayer` below trims the slash before routing.
        .route("/robots.txt", get(robots::handler))
        .merge(operational_routes(&server_state, ops_listener.is_none()))
        .route(
            "/preview/manifest.json",
            get(preview::manifest_handler).with_state(server_state.clone()),
        )
        // `NormalizePathLayer::trim_trailing_slash()` is wrapped around
        // the whole app a few lines below — it rewrites `/preview/` to
        // `/preview` before the router runs, so a single literal route
        // handles both forms.
        .route(
            "/preview",
            get(preview::index_handler).with_state(server_state.clone()),
        )
        .route(
            "/preview/{*path}",
            get(preview::asset_handler).with_state(server_state.clone()),
        )
        // The HTML workbench's stylesheets and scripts at versioned,
        // immutable URLs below the base URL, which every API mount's pages
        // link (#1220).
        .merge(api_common::workbench::assets::router());

    // Admin routes (protected by bearer token auth, not CORS)
    // /mcp last and conditionally: `api_mcp::router` wraps the transport in
    // the bearer guard, so nesting the service directly would publish it
    // unauthenticated. CORS stays permissive like the rest — the token is the
    // control, not the origin.
    if let Some((swap, auth, hosts)) = &mcp_wiring {
        public = public.nest(
            "/mcp",
            api_mcp::router(swap.clone(), auth.clone(), hosts.clone()),
        );
        info!("MCP endpoint enabled at /mcp (bearer auth required)");
    }

    let admin_routes = Router::new()
        .route(
            "/admin/collections/reload",
            post(admin::reload_handler).with_state(server_state.clone()),
        )
        .route(
            "/admin/cache-plan",
            get(cache_plan::handler).with_state(server_state.clone()),
        );

    // The 404 page's base URL comes from the reloadable EDR state, as every
    // API's links do, so a reload that changes `base_url` or
    // `trust_proxy_headers` moves it too.
    let edr_state = server_state.edr.clone();
    let app = with_html_pages(public.merge(admin_routes), move |headers| {
        let edr = edr_state.load();
        api_common::request_base_url(&edr.base_url, edr.trust_proxy_headers, headers)
    });
    // A partial catalog is not cached while collections load (#317).
    let app = app.layer(axum::middleware::from_fn_with_state(
        server_state.clone(),
        admin::loading_cache_control,
    ));
    let app = admin::with_request_layers(app).layer(axum::middleware::from_fn_with_state(
        server_state.clone(),
        admin::client_network_middleware,
    ));

    // Normalize trailing slashes (e.g., /wms/ → /wms) before routing
    let app = NormalizePathLayer::trim_trailing_slash().layer(app);

    // The operations listener (#586). It never gets the shutdown signal, so
    // `/metrics` and `/health` answer while requests drain and the state
    // snapshots are written, until the process exits. The admin routes stay
    // on the public port: they have a token of their own.
    if let Some(ops_listener) = ops_listener {
        let ops = admin::with_ops_request_layers(operational_routes(&server_state, true));
        tokio::spawn(listener::serve(
            ops_listener,
            NormalizePathLayer::trim_trailing_slash().layer(ops),
            listener::ConnectionLimits {
                max_connections: listener::OPS_MAX_CONNECTIONS,
                ..Default::default()
            },
            std::future::pending(),
        ));
    }

    info!("Serving HTTP on {addr}; {configured} collection(s) load behind it");

    // hyper's HTTP/1 and HTTP/2 server with a timer: header reads, idle
    // keep-alive connections, unanswered HTTP/2 pings, stalled writes,
    // request bodies, HTTP/2 streams and open connections are bounded
    // (`listener.rs`).
    listener::serve(
        listener,
        app,
        listener::ConnectionLimits::default(),
        shutdown_signal(),
    )
    .await;

    server_state.recovery_shutdown.shutdown();
    // Each startup publish holds the lock: a collection still loading
    // publishes nothing after this.
    let _reload_guard = server_state.reload_lock.lock().await;
    // The engines holding push-fed state (WIS2 CAP and BUFR), the GRIB
    // sources' catalogs (#1559) and the remote NetCDF collections' flush a
    // state snapshot in `shutdown()`: a blocking encode and save each, under
    // their own key through their own writer, sharing nothing but the store,
    // whose saves are atomic per key. They run side by side on the blocking
    // pool, so the slowest flush, not the sum of them, is what the
    // container's stop timeout must cover (#1043). As before, nothing bounds
    // the wait but that timeout: a flush cut short keeps the previous
    // snapshot.
    let mut flushes = Vec::new();
    macro_rules! flush_state {
        ($($field:ident),* $(,)?) => {$(
            for engine in server_state.$field.read().unwrap_or_else(|e| e.into_inner()).iter() {
                let engine = engine.clone();
                flushes.push(tokio::task::spawn_blocking(move || engine.shutdown()));
            }
        )*};
    }
    flush_state!(cap_engines, bufr_engines, grib_engines, netcdf_engines);
    // Signal every other polling loop to stop.
    macro_rules! signal_shutdown {
        ($($field:ident),* $(,)?) => {$(
            for engine in server_state.$field.read().unwrap_or_else(|e| e.into_inner()).iter() {
                engine.shutdown();
            }
        )*};
    }
    signal_shutdown!(
        geotiff_engines,
        querydata_engines,
        zarr_engines,
        satellite_engines,
        odim_engines,
        odim_volume_engines,
        postgis_engines,
        nowcast_engines,
        station_grid_engines,
        period_engines,
    );
    for flush in flushes {
        if let Err(e) = flush.await {
            error!("State snapshot flush did not finish: {e}");
        }
    }
    info!("Server shut down gracefully");
}

async fn shutdown_signal() {
    let ctrl_c = async {
        signal::ctrl_c()
            .await
            .expect("Failed to install Ctrl+C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        signal::unix::signal(signal::unix::SignalKind::terminate())
            .expect("Failed to install SIGTERM handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => info!("Received Ctrl+C, shutting down..."),
        _ = terminate => info!("Received SIGTERM, shutting down..."),
    }
}

/// `/health`, and `/metrics` when `metrics`: on the public port, which
/// leaves `/metrics` out when `[server] ops_listen` serves it, and on that
/// listener. `/health` is on both, since load balancers and orchestrators
/// probe the port they send traffic to.
fn operational_routes(state: &AdminState, metrics: bool) -> Router {
    let routes = Router::new().route(
        "/health",
        get(admin::health_handler).with_state(state.clone()),
    );
    if !metrics {
        return routes;
    }
    routes.route(
        "/metrics",
        get(admin::metrics_handler).with_state(state.clone()),
    )
}

/// Services outside the shared OGC API, linked from its landing page: EDR,
/// 3D Tiles, WMS and operational endpoints. The per-API Maps, Tiles and
/// Features services stay routed but are not advertised: the shared root
/// serves all three (#789). `metrics`: whether this port serves `/metrics`.
fn related_services(metrics: bool) -> Vec<api_common::shared::RelatedLink> {
    let link = |path: &str, rel: &'static str, media_type: &'static str, title: &str| {
        api_common::shared::RelatedLink {
            path: path.to_string(),
            rel,
            media_type,
            title: title.to_string(),
        }
    };
    let json = "application/json";
    let mut links = vec![
        link("/edr/", "child", json, "EDR API"),
        link("/3dtiles/", "child", json, "3D Tiles API"),
        link(
            "/wms?SERVICE=WMS&REQUEST=GetCapabilities",
            "related",
            "text/xml",
            "WMS 1.3.0 Capabilities",
        ),
        link("/health", "health", json, "Health status"),
    ];
    if metrics {
        links.push(link(
            "/metrics",
            "metrics",
            "text/plain",
            "Prometheus metrics",
        ));
    }
    links
}

/// `router` answering a path no route serves (#1132): an HTML 404 page for
/// a request that asked for HTML, the empty 404 for any other. Nested APIs
/// without a fallback of their own inherit it. `base_url` resolves the
/// external base URL of a request, as every API's links do.
///
/// Every HTML answer, that page included, then carries a
/// Content-Security-Policy (#1608): `api_common::csp::html_pages`.
fn with_html_pages<B>(router: Router, base_url: B) -> Router
where
    B: Fn(&axum::http::HeaderMap) -> String + Clone + Send + Sync + 'static,
{
    let page_base = base_url.clone();
    let router = router.fallback(
        move |axum::extract::OriginalUri(uri): axum::extract::OriginalUri,
              headers: axum::http::HeaderMap| {
            let base = base_url(&headers);
            async move { api_common::errors::not_found(&base, &uri, &headers) }
        },
    );
    api_common::csp::html_pages(router, page_base)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An unknown path is an HTML 404 page for a browser, in the workspace
    /// its path is under, nested APIs included; any other client gets the
    /// empty 404 (#1132).
    #[tokio::test]
    async fn unknown_paths_are_an_html_404_for_browsers_only() {
        use tower::ServiceExt;
        let edr = api_common::errors::html_errors(
            Router::new().route("/collections", get(|| async { "ok" })),
            "edr",
            api_common::mounts::EDR,
            api_common::errors::pages(|_| "https://x".into(), |_| false),
        );
        let app = with_html_pages(Router::new().nest(api_common::mounts::EDR, edr), |_| {
            "https://x".to_owned()
        });
        let fetch = |uri: &str, accept: Option<&str>| {
            let mut request = axum::http::Request::builder().uri(uri);
            if let Some(accept) = accept {
                request = request.header(axum::http::header::ACCEPT, accept);
            }
            let request = request.body(axum::body::Body::empty()).unwrap();
            let app = app.clone();
            async move {
                let response = app.oneshot(request).await.unwrap();
                let status = response.status();
                let media = response
                    .headers()
                    .get(axum::http::header::CONTENT_TYPE)
                    .map(|v| v.to_str().unwrap().to_owned());
                let csp = response
                    .headers()
                    .contains_key(axum::http::header::CONTENT_SECURITY_POLICY);
                let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .unwrap();
                // #1608: the HTML pages, and only they, carry the policy.
                assert_eq!(
                    csp,
                    media.as_deref().is_some_and(|m| m.starts_with("text/html"))
                );
                (status, media, String::from_utf8(body.to_vec()).unwrap())
            }
        };
        let browser = Some("text/html,application/xhtml+xml,*/*;q=0.8");
        for (uri, accept, catalog) in [
            ("/nope", browser, "https://x/collections?f=html"),
            ("/edr/nope", browser, "https://x/edr/collections?f=html"),
            ("/edr/collections/a/nope?x=1", None, ""),
            ("/nope?f=html", None, "https://x/collections?f=html"),
        ] {
            let (status, media, body) = fetch(uri, accept).await;
            assert_eq!(status, axum::http::StatusCode::NOT_FOUND, "{uri}");
            if catalog.is_empty() {
                assert!(body.is_empty(), "{uri}: {body}");
                continue;
            }
            assert_eq!(media.as_deref(), Some("text/html; charset=utf-8"), "{uri}");
            assert!(body.contains("Page not found"), "{uri}");
            assert!(
                body.contains(&format!("href=\"{catalog}\"")),
                "{uri}: {body}"
            );
        }
        let (status, _, body) = fetch("/edr/collections", browser).await;
        assert_eq!((status, body.as_str()), (axum::http::StatusCode::OK, "ok"));
    }

    #[test]
    fn parse_collection_list_trims_and_drops_empties() {
        assert_eq!(parse_collection_list("a, b ,,c"), vec!["a", "b", "c"]);
        assert!(parse_collection_list("  ,  ").is_empty());
    }

    #[test]
    fn related_services_omit_the_superseded_per_api_services() {
        // The shared root serves Maps, Tiles and Features (#789); their
        // per-API services stay routed but are not advertised.
        let paths: Vec<_> = related_services(true).into_iter().map(|l| l.path).collect();
        for mount in [
            api_common::mounts::FEATURES,
            api_common::mounts::MAPS,
            api_common::mounts::TILES,
        ] {
            assert!(
                !paths.iter().any(|p| p.starts_with(&format!("{mount}/"))),
                "{mount} in {paths:?}"
            );
        }
        assert!(paths.iter().any(|p| p == "/edr/"));
    }

    #[test]
    fn parse_port_accepts_valid() {
        assert_eq!(parse_port("8080"), 8080);
        assert_eq!(parse_port(" 1 "), 1);
        assert_eq!(parse_port("65535"), 65535);
    }

    #[tokio::test]
    async fn bind_auto_port_picks_start_when_free() {
        // Grab a free port from the OS as the scan start. We can't release and
        // re-bind it atomically, so don't assert an exact match (another process
        // could claim it in the gap); instead assert the scan lands within the
        // window starting at `free`. The skips-used-port test covers advancing
        // past a held port.
        let probe = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let free = probe.local_addr().unwrap().port();
        drop(probe);

        let (listener, _addr) = bind_auto_port("127.0.0.1", free)
            .await
            .expect("should find a free port in the scan window");
        let chosen = listener.local_addr().unwrap().port();
        assert!(
            chosen >= free && chosen < free.saturating_add(AUTO_PORT_SCAN),
            "expected a port in [{free}, {}), got {chosen}",
            free.saturating_add(AUTO_PORT_SCAN)
        );
    }

    #[tokio::test]
    async fn bind_auto_port_skips_used_port() {
        // Hold a port, then confirm the scan moves past it to a higher one.
        let held = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let start = held.local_addr().unwrap().port();

        let (listener, _addr) = bind_auto_port("127.0.0.1", start)
            .await
            .expect("should find a free port above the held one");
        let chosen = listener.local_addr().unwrap().port();
        assert!(
            chosen > start,
            "expected a port above {start}, got {chosen}"
        );
    }
}
