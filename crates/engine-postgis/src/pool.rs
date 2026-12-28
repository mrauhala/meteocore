//! Per-URL deadpool-postgres pool registry.
//!
//! Collections sharing a normalized DSN `(host, port, db, user, sslmode)`
//! share one `Arc<Pool>`. Pool lifecycle is independent of engine lifecycle
//! so `/admin/collections/reload` can reuse pools across config swaps by
//! identity — see the reload contract in the plan doc.
//!
//! Password binding: the registry refuses to hand the same `(host, port,
//! db, user, sslmode)` two different passwords. This prevents a config
//! typo from silently splitting a pool into two.
//!
//! TLS: v1 ships `NoTls`. Real TLS wiring lands with #110. The TLS-
//! related crates (rustls, tokio-postgres-rustls, rustls-native-certs,
//! webpki-roots) are deliberately NOT in Cargo.toml until then —
//! carrying them would imply support that doesn't exist.

use std::collections::HashMap;
use std::num::NonZeroU32;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use deadpool_postgres::{ManagerConfig, Pool, PoolError, RecyclingMethod, Runtime, TimeoutType};
use ds_core::error::DataServerError;
use thiserror::Error;
use tokio_postgres::config::{Host, SslMode};
use tokio_postgres::{Config as PgConfig, NoTls};

/// Hard cap enforced on every pool. Server-side `max_connections` is usually
/// 100; 32 leaves plenty of headroom for multiple collections on one DB.
pub const HARD_POOL_CAP: u32 = 32;

/// The longest a checkout waits for a pooled connection to come free: the
/// longest request deadline, an EDR query's or a Features page's 30 s. A
/// request under a deadline stops waiting at its deadline first
/// (`statement_deadline::Checkouts`); a checkout without one, such as the
/// poll's metadata refresh, now waits no longer than a request could, rather
/// than for as long as every connection stays checked out. Past it the
/// checkout is [`DataServerError::ResourceExhausted`] ([`checkout_error`]).
pub const POOL_WAIT_TIMEOUT: Duration = Duration::from_secs(30);

/// How long opening one TCP connection to the database may take, unless the
/// DSN sets its own `connect_timeout` ([`with_connect_timeout`]). Without
/// one, connecting to a host that drops packets lasts until the operating
/// system gives up, minutes later, and holds a pool slot and the caller
/// meanwhile (#1617).
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// How long the server may take to answer a new connection's startup and
/// authentication, past its TCP connect: a host that accepts connections
/// and never answers is no `connect_timeout` ([`create_timeout`]).
const STARTUP_TIMEOUT: Duration = Duration::from_secs(5);

/// Errors produced by the registry. Never leak raw DB error strings to the
/// caller — those get mapped in the engine layer.
#[derive(Debug, Error)]
pub enum RegistryError {
    #[error("DSN parse error: {0}")]
    DsnParse(#[from] tokio_postgres::Error),
    #[error(
        "pool for {host}:{port}/{db} (user '{user}') already registered with a different password"
    )]
    PasswordMismatch {
        host: String,
        port: u16,
        db: String,
        user: String,
    },
    #[error("pool size {size} exceeds hard cap {HARD_POOL_CAP}")]
    SizeCapped { size: u32 },
    #[error("deadpool build error: {0}")]
    PoolBuild(String),
}

/// Normalized identity of a pool. Two DSNs sharing this tuple share a pool.
#[derive(Debug, Clone, Hash, PartialEq, Eq)]
pub struct PoolKey {
    pub host: String,
    pub port: u16,
    pub db: String,
    pub user: String,
    pub sslmode: String,
}

impl std::fmt::Display for PoolKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}@{}:{}/{}", self.user, self.host, self.port, self.db)
    }
}

/// Default pool size. Matches the render-semaphore formula
/// (`max(4, cores*2)`) capped at 16 so the two scale together under load.
pub fn default_pool_size() -> NonZeroU32 {
    let parallelism = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    let size = (parallelism * 2).clamp(4, 16) as u32;
    // clamp(4, 16) guarantees >= 4; unwrap is safe.
    NonZeroU32::new(size).expect("clamp floor is 4")
}

/// Clamp a caller-supplied size against [`HARD_POOL_CAP`].
pub fn clamp_pool_size(size: u32) -> Result<NonZeroU32, RegistryError> {
    if size == 0 {
        return Err(RegistryError::SizeCapped { size });
    }
    if size > HARD_POOL_CAP {
        return Err(RegistryError::SizeCapped { size });
    }
    Ok(NonZeroU32::new(size).expect("non-zero checked above"))
}

/// Parse a DSN and derive the pool key + extracted password.
///
/// Returned `PgConfig` is the tokio-postgres config ready for `Manager::new`.
/// Password is returned separately so the registry can detect two callers
/// registering the same `(host, port, db, user, sslmode)` with different
/// passwords.
pub fn normalize_dsn(dsn: &str) -> Result<(PgConfig, PoolKey, Option<String>), RegistryError> {
    let pg_config = PgConfig::from_str(dsn)?;

    let host = pg_config
        .get_hosts()
        .first()
        .map(|h| match h {
            Host::Tcp(s) => s.clone(),
            // tokio-postgres has Unix-socket hosts only on Unix targets.
            #[cfg(unix)]
            Host::Unix(p) => p.to_string_lossy().into_owned(),
        })
        .unwrap_or_else(|| "localhost".to_string());
    let port = pg_config.get_ports().first().copied().unwrap_or(5432);
    let db = pg_config.get_dbname().unwrap_or("").to_string();
    let user = pg_config.get_user().unwrap_or("").to_string();
    let sslmode = sslmode_str(pg_config.get_ssl_mode());
    let password = pg_config
        .get_password()
        .map(|bytes| String::from_utf8_lossy(bytes).into_owned());

    let key = PoolKey {
        host,
        port,
        db,
        user,
        sslmode,
    };
    Ok((pg_config, key, password))
}

fn sslmode_str(mode: SslMode) -> String {
    // `SslMode` is `#[non_exhaustive]` in tokio-postgres so a literal
    // match forces a catch-all — that would silently collapse any future
    // variant into a single string and let two collections with
    // different TLS modes accidentally share a pool. Use the Debug
    // representation instead: every variant produces a unique string,
    // forward-compatible when new variants are added upstream.
    format!("{mode:?}").to_ascii_lowercase()
}

struct PoolEntry {
    pool: Arc<Pool>,
    size_used: u32,
    password: Option<String>,
}

/// In-memory registry of pools keyed by [`PoolKey`].
///
/// Not thread-safe across `get_or_create` calls by design — the caller
/// (server reload path) serializes registry construction.
#[derive(Default)]
pub struct PoolRegistry {
    pools: HashMap<PoolKey, PoolEntry>,
}

impl std::fmt::Debug for PoolRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PoolRegistry")
            .field("len", &self.pools.len())
            .field(
                "keys",
                &self.pools.keys().map(|k| k.to_string()).collect::<Vec<_>>(),
            )
            .finish()
    }
}

impl PoolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Build a new pool, or return the existing pool for this key.
    ///
    /// First-caller-wins on size: if the pool was previously built with a
    /// different size, the existing pool is returned and an INFO log line is
    /// emitted. Callers that want deterministic max-sizing should compute
    /// `max(requested_sizes)` across all collections on the same DSN before
    /// calling this method. Password mismatch is a hard error.
    pub fn get_or_create(
        &mut self,
        dsn: &str,
        size: NonZeroU32,
    ) -> Result<Arc<Pool>, RegistryError> {
        if size.get() > HARD_POOL_CAP {
            return Err(RegistryError::SizeCapped { size: size.get() });
        }
        let (pg_config, key, password) = normalize_dsn(dsn)?;

        if let Some(entry) = self.pools.get(&key) {
            if entry.password != password {
                return Err(RegistryError::PasswordMismatch {
                    host: key.host.clone(),
                    port: key.port,
                    db: key.db.clone(),
                    user: key.user.clone(),
                });
            }
            if size.get() != entry.size_used {
                tracing::info!(
                    pool_key = %key,
                    existing_size = entry.size_used,
                    requested_size = size.get(),
                    "pool already built; first-caller-wins on size. For max-wins, pre-compute max per DSN before get_or_create."
                );
            }
            return Ok(entry.pool.clone());
        }

        // WARN unconditionally on non-loopback hosts until #110 wires
        // real TLS. Previously the warning was suppressed when the
        // operator set `sslmode=require` — which is exactly the case
        // that deserves the loudest signal: they asked for TLS and are
        // silently getting plaintext.
        let loopback = matches!(
            key.host.as_str(),
            "localhost" | "127.0.0.1" | "::1" | "[::1]"
        );
        if !loopback {
            tracing::warn!(
                pool_key = %key,
                sslmode = %key.sslmode,
                "v1 hardcodes NoTls regardless of sslmode='{}'; credentials are sent in plaintext for this non-loopback host. TLS is tracked in #110; until then, reach the database over a private network, VPN, or SSH tunnel.",
                key.sslmode
            );
        }

        let pg_config = with_connect_timeout(pg_config);
        let create = create_timeout(&pg_config);
        let pool = Arc::new(build_pool(
            pg_config,
            size.get() as usize,
            Some(POOL_WAIT_TIMEOUT),
            create,
        )?);

        self.pools.insert(
            key,
            PoolEntry {
                pool: pool.clone(),
                size_used: size.get(),
                password,
            },
        );

        Ok(pool)
    }

    /// Pre-register a live pool for `dsn` without building anything —
    /// incremental reload support (#574). A reused engine keeps its pool
    /// across reloads; seeding it into the load's registry lets a REBUILT
    /// collection on the same DSN join that existing pool instead of opening
    /// a second one. Without this, repeated single-collection edits would
    /// ratchet DSN-sharing collections toward one dedicated pool each (the
    /// registry is per-load and only dedups among freshly built engines).
    /// First registration wins — an existing entry for the key is kept.
    pub fn seed(&mut self, dsn: &str, pool: Arc<Pool>) -> Result<(), RegistryError> {
        let (_pg_config, key, password) = normalize_dsn(dsn)?;
        self.pools.entry(key).or_insert_with(|| PoolEntry {
            size_used: pool.status().max_size as u32,
            pool,
            password,
        });
        Ok(())
    }

    pub fn len(&self) -> usize {
        self.pools.len()
    }

    pub fn is_empty(&self) -> bool {
        self.pools.is_empty()
    }
}

/// `pg_config` with a bound on each TCP connect: the DSN's own
/// `connect_timeout`, else [`CONNECT_TIMEOUT`].
fn with_connect_timeout(mut pg_config: PgConfig) -> PgConfig {
    if pg_config.get_connect_timeout().is_none() {
        pg_config.connect_timeout(CONNECT_TIMEOUT);
    }
    pg_config
}

/// The bound on opening a pooled connection, startup and authentication
/// included: a connect timeout for each host the DSN lists, which are tried
/// in turn, and [`STARTUP_TIMEOUT`].
fn create_timeout(pg_config: &PgConfig) -> Duration {
    let hosts = pg_config.get_hosts().len().max(1) as u32;
    let connect = pg_config.get_connect_timeout().copied();
    connect.unwrap_or(CONNECT_TIMEOUT) * hosts + STARTUP_TIMEOUT
}

/// A pool of `max_size` connections to `pg_config`, whose checkouts wait at
/// most `wait` for one to come free and `create` for a new one to open.
fn build_pool(
    pg_config: PgConfig,
    max_size: usize,
    wait: Option<Duration>,
    create: Duration,
) -> Result<Pool, RegistryError> {
    // Recycling is `Fast` — no SQL probe on checkout. Session
    // limits (statement_timeout, lock_timeout) are enforced via
    // `ALTER ROLE meteocore_ro SET ...` (see crate README). A
    // `Custom(SET ...)` recycle query would only run *between*
    // checkouts, not on the first use of a freshly-connected
    // client, leaving a window where the timeouts aren't in effect.
    let mgr_config = ManagerConfig {
        recycling_method: RecyclingMethod::Fast,
    };
    // TODO(#110): wire rustls so sslmode=require is actually enforced.
    // Until then ALL connections use NoTls regardless of the parsed
    // sslmode — the WARN above is the only signal for non-loopback,
    // non-require deployments.
    let manager = deadpool_postgres::Manager::from_config(pg_config, NoTls, mgr_config);
    // The timeouts need the runtime: deadpool times them on it.
    Pool::builder(manager)
        .max_size(max_size)
        .runtime(Runtime::Tokio1)
        .wait_timeout(wait)
        .create_timeout(Some(create))
        .build()
        .map_err(|e| RegistryError::PoolBuild(e.to_string()))
}

/// A pool to a database nothing listens on, with room for `max_size`
/// connections: at `0` every checkout waits, for `wait` or for good.
#[cfg(test)]
pub(crate) fn test_pool(max_size: usize, wait: Option<Duration>) -> Pool {
    let (pg_config, _, _) = normalize_dsn("postgres://user:pw@127.0.0.1:1/db").expect("test DSN");
    build_pool(pg_config, max_size, wait, CONNECT_TIMEOUT).expect("test pool")
}

/// A failed checkout as the engine answers it: a wait the pool's
/// [`POOL_WAIT_TIMEOUT`] ended is [`DataServerError::ResourceExhausted`], a
/// 503 to retry, logged at WARN; any other failure (the database
/// unreachable, its connect or create timeout included, a refused login)
/// the opaque 500, as before.
pub(crate) fn checkout_error(e: PoolError) -> DataServerError {
    match e {
        PoolError::Timeout(TimeoutType::Wait) => {
            tracing::warn!(
                wait_secs = POOL_WAIT_TIMEOUT.as_secs(),
                "postgis: no pooled connection came free within the pool's wait timeout"
            );
            DataServerError::ResourceExhausted
        }
        e => DataServerError::Engine(format!("pool acquire failed: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nz(n: u32) -> NonZeroU32 {
        NonZeroU32::new(n).unwrap()
    }

    /// #1617: every pool bounds its TCP connects, by the DSN's own
    /// `connect_timeout` when it sets one, and the whole opening of a
    /// connection by that per host plus the startup allowance.
    #[test]
    fn opening_a_connection_is_bounded() {
        let config = |dsn: &str| with_connect_timeout(normalize_dsn(dsn).unwrap().0);
        let default = config("postgres://u:p@db.example.com/d");
        assert_eq!(default.get_connect_timeout(), Some(&CONNECT_TIMEOUT));
        assert_eq!(create_timeout(&default), CONNECT_TIMEOUT + STARTUP_TIMEOUT);

        let own = config("postgres://u:p@a.example.com,b.example.com/d?connect_timeout=2");
        let two = Duration::from_secs(2);
        assert_eq!(own.get_connect_timeout(), Some(&two));
        assert_eq!(create_timeout(&own), two * 2 + STARTUP_TIMEOUT);

        let pool = PoolRegistry::new()
            .get_or_create("postgres://u:p@db.example.com/d", nz(1))
            .unwrap();
        assert_eq!(
            pool.timeouts().create,
            Some(CONNECT_TIMEOUT + STARTUP_TIMEOUT)
        );
    }

    /// A server that accepts connections and never answers holds a checkout
    /// only until the create timeout, and frees its slot: the next checkout
    /// tries again rather than waiting for it.
    #[tokio::test]
    async fn a_checkout_gives_up_on_a_silent_server() {
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = silent.local_addr().unwrap().port();
        let (pg_config, _, _) =
            normalize_dsn(&format!("postgres://u:p@127.0.0.1:{port}/d")).unwrap();
        let create = Duration::from_millis(50);
        let pool = build_pool(pg_config, 1, Some(POOL_WAIT_TIMEOUT), create).unwrap();
        for _ in 0..2 {
            let checkout = tokio::time::timeout(Duration::from_secs(5), pool.get()).await;
            let error = match checkout.expect("the create timeout ends the checkout") {
                Err(e) => e,
                Ok(_) => panic!("nothing answers the startup message"),
            };
            assert!(
                matches!(error, PoolError::Timeout(TimeoutType::Create)),
                "{error:?}"
            );
            assert!(matches!(checkout_error(error), DataServerError::Engine(_)));
        }
    }

    #[test]
    fn default_size_in_range() {
        let s = default_pool_size().get();
        assert!((4..=16).contains(&s), "got {s}");
    }

    #[test]
    fn clamp_rejects_zero() {
        assert!(clamp_pool_size(0).is_err());
    }

    #[test]
    fn clamp_rejects_above_cap() {
        assert!(clamp_pool_size(33).is_err());
        assert!(clamp_pool_size(100).is_err());
    }

    #[test]
    fn clamp_accepts_edges() {
        assert_eq!(clamp_pool_size(1).unwrap().get(), 1);
        assert_eq!(clamp_pool_size(HARD_POOL_CAP).unwrap().get(), HARD_POOL_CAP);
    }

    #[test]
    fn normalize_minimal_dsn() {
        let (_cfg, key, pw) =
            normalize_dsn("postgres://alice:secret@db.example.com:5433/weather").unwrap();
        assert_eq!(key.host, "db.example.com");
        assert_eq!(key.port, 5433);
        assert_eq!(key.db, "weather");
        assert_eq!(key.user, "alice");
        assert_eq!(pw.as_deref(), Some("secret"));
    }

    #[test]
    fn normalize_default_port() {
        let (_cfg, key, _pw) = normalize_dsn("postgres://alice@db.example.com/weather").unwrap();
        assert_eq!(key.port, 5432);
    }

    #[test]
    fn normalize_sslmode_default_is_prefer() {
        // tokio-postgres default SslMode is Prefer.
        let (_cfg, key, _pw) = normalize_dsn("postgres://alice@db.example.com/weather").unwrap();
        assert_eq!(key.sslmode, "prefer");
    }

    #[test]
    fn normalize_sslmode_override() {
        let (_cfg, key, _pw) =
            normalize_dsn("postgres://alice@db.example.com/weather?sslmode=require").unwrap();
        assert_eq!(key.sslmode, "require");
    }

    #[test]
    fn pool_key_equality_ignores_password_identity() {
        // Two DSNs with the same identity but different passwords produce the
        // same PoolKey (password tracked separately).
        let (_c1, k1, p1) = normalize_dsn("postgres://alice:p1@h/d").unwrap();
        let (_c2, k2, p2) = normalize_dsn("postgres://alice:p2@h/d").unwrap();
        assert_eq!(k1, k2);
        assert_ne!(p1, p2);
    }

    #[test]
    fn get_or_create_reuses_pool_for_same_key() {
        let mut r = PoolRegistry::new();
        let p1 = r
            .get_or_create("postgres://alice:s@h:5432/d", nz(4))
            .unwrap();
        let p2 = r
            .get_or_create("postgres://alice:s@h:5432/d", nz(4))
            .unwrap();
        assert!(Arc::ptr_eq(&p1, &p2));
        assert_eq!(r.len(), 1);
    }

    /// Incremental reload (#574): a fresh load's registry seeded with a
    /// reused engine's pool hands that SAME pool to a rebuilt collection on
    /// the same DSN, keeping per-DSN sharing a standing invariant.
    #[test]
    fn seed_makes_get_or_create_join_the_live_pool() {
        let dsn = "postgres://alice:s@h:5432/d";
        let mut old = PoolRegistry::new();
        let live = old.get_or_create(dsn, nz(4)).unwrap();

        let mut fresh = PoolRegistry::new();
        fresh.seed(dsn, live.clone()).unwrap();
        let joined = fresh.get_or_create(dsn, nz(4)).unwrap();
        assert!(Arc::ptr_eq(&live, &joined));
        assert_eq!(fresh.len(), 1);
    }

    #[test]
    fn get_or_create_reuses_on_size_mismatch() {
        // First-caller-wins on size; second call with different size reuses
        // the pool and logs INFO (not asserted here).
        let mut r = PoolRegistry::new();
        let p1 = r
            .get_or_create("postgres://alice:s@h:5432/d", nz(4))
            .unwrap();
        let p2 = r
            .get_or_create("postgres://alice:s@h:5432/d", nz(16))
            .unwrap();
        assert!(Arc::ptr_eq(&p1, &p2));
        assert_eq!(r.len(), 1);
    }

    #[test]
    fn get_or_create_rejects_password_mismatch() {
        let mut r = PoolRegistry::new();
        let _ = r
            .get_or_create("postgres://alice:s1@h:5432/d", nz(4))
            .unwrap();
        let err = r
            .get_or_create("postgres://alice:s2@h:5432/d", nz(4))
            .unwrap_err();
        assert!(matches!(err, RegistryError::PasswordMismatch { .. }));
    }

    #[test]
    fn get_or_create_rejects_oversized() {
        let mut r = PoolRegistry::new();
        let err = r
            .get_or_create("postgres://alice:s@h:5432/d", nz(100))
            .unwrap_err();
        assert!(matches!(err, RegistryError::SizeCapped { size: 100 }));
    }

    #[test]
    fn separate_dbs_get_separate_pools() {
        let mut r = PoolRegistry::new();
        let p1 = r
            .get_or_create("postgres://alice:s@h:5432/one", nz(4))
            .unwrap();
        let p2 = r
            .get_or_create("postgres://alice:s@h:5432/two", nz(4))
            .unwrap();
        assert!(!Arc::ptr_eq(&p1, &p2));
        assert_eq!(r.len(), 2);
    }

    #[test]
    fn separate_users_get_separate_pools() {
        let mut r = PoolRegistry::new();
        let p1 = r
            .get_or_create("postgres://alice:s@h:5432/d", nz(4))
            .unwrap();
        let p2 = r.get_or_create("postgres://bob:s@h:5432/d", nz(4)).unwrap();
        assert!(!Arc::ptr_eq(&p1, &p2));
    }

    /// Every registry pool bounds a checkout's wait for a free connection.
    #[test]
    fn registry_pools_bound_the_wait_for_a_connection() {
        let mut r = PoolRegistry::new();
        let pool = r
            .get_or_create("postgres://alice:s@h:5432/d", nz(4))
            .unwrap();
        assert_eq!(pool.timeouts().wait, Some(POOL_WAIT_TIMEOUT));
    }

    /// A checkout that waited out the pool's wait timeout is the retryable
    /// 503, not the opaque 500 a refused connection is.
    #[tokio::test]
    async fn a_wait_past_the_pool_timeout_is_resource_exhausted() {
        let full = test_pool(0, Some(Duration::from_millis(20)));
        let started = std::time::Instant::now();
        let err = checkout_error(full.get().await.expect_err("no connection is free"));
        assert!(matches!(err, DataServerError::ResourceExhausted), "{err:?}");
        assert!(started.elapsed() < Duration::from_secs(5));

        let unreachable = test_pool(1, Some(Duration::from_millis(20)));
        let err = checkout_error(unreachable.get().await.expect_err("nothing listens"));
        assert!(matches!(err, DataServerError::Engine(_)), "{err:?}");
    }
}
