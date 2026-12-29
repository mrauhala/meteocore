//! Per-URL deadpool-postgres pool registry.
//!
//! Collections sharing a normalized DSN `(host, port, db, user, sslmode,
//! sslrootcert)` share one `Arc<DbPool>`. Pool lifecycle is independent of engine lifecycle
//! so `/admin/collections/reload` can reuse pools across config swaps by
//! identity — see the reload contract in the plan doc.
//!
//! Password binding: the registry refuses to hand the same `(host, port,
//! db, user, sslmode)` two different passwords. This prevents a config
//! typo from silently splitting a pool into two.
//!
//! TLS: [`crate::tls`]. A pool keeps the connector its connections were
//! opened with ([`DbPool`]), so nothing reaches the database another way.

use std::collections::HashMap;
use std::num::NonZeroU32;
use std::ops::Deref;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use deadpool_postgres::{ManagerConfig, Pool, PoolError, RecyclingMethod, Runtime, TimeoutType};
use ds_core::error::DataServerError;
use thiserror::Error;
use tokio::task::JoinHandle;
use tokio_postgres::config::Host;
use tokio_postgres::{Client, Config as PgConfig};

use crate::tls::{Connector, Driver, SslMode, TlsError, TlsSettings};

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
    #[error("DSN: {0}")]
    Tls(#[from] TlsError),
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
    pub sslrootcert: Option<String>,
}

impl std::fmt::Display for PoolKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}@{}:{}/{}", self.user, self.host, self.port, self.db)
    }
}

/// Hex digits of a [`PoolKey::label`]: 48 bits, so two pools of one server
/// do not share a label in practice.
const LABEL_LEN: usize = 12;

impl PoolKey {
    /// The pool's default label on the public `/metrics` (#586): the first
    /// [`LABEL_LEN`] hex digits of a SHA-256 of the key, naming no user,
    /// host or database. The same in every process and release, so a series
    /// survives a restart. An identifier, not a secret: whoever guesses the
    /// whole key can confirm it.
    pub fn label(&self) -> String {
        use sha2::{Digest, Sha256};
        let port = self.port.to_string();
        let mut hash = Sha256::new();
        for part in [
            self.host.as_str(),
            port.as_str(),
            self.db.as_str(),
            self.user.as_str(),
            self.sslmode.as_str(),
            self.sslrootcert.as_deref().unwrap_or(""),
        ] {
            // No part of a DSN holds a NUL, so parts never run together.
            hash.update(part.as_bytes());
            hash.update([0]);
        }
        let mut label: String = hash
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        label.truncate(LABEL_LEN);
        label
    }

    /// The database the pool connects to, for the log: no user.
    fn database(&self) -> String {
        format!("{}:{}/{}", self.host, self.port, self.db)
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

/// A parsed DSN.
#[derive(Debug, Clone)]
pub struct Dsn {
    /// The tokio-postgres config; [`Connector::new`] sets its `sslmode`.
    pub config: PgConfig,
    pub key: PoolKey,
    /// Apart from the key, so the registry can detect two callers
    /// registering one key with different passwords.
    pub password: Option<String>,
    pub tls: TlsSettings,
}

/// Parse a DSN and derive its pool key. Reads no file.
pub fn normalize_dsn(dsn: &str) -> Result<Dsn, RegistryError> {
    let (tls, dsn) = crate::tls::take_ssl_params(dsn)?;
    let mut config = PgConfig::from_str(&dsn)?;
    if config.get_hosts().is_empty() {
        // An address without a host name is the name, as in libpq: what TLS
        // verifies the server against, and the driver refuses TLS without.
        for address in config.get_hostaddrs().to_vec() {
            config.host(address.to_string());
        }
    }

    let host = config
        .get_hosts()
        .first()
        .map(|h| match h {
            Host::Tcp(s) => s.clone(),
            // tokio-postgres has Unix-socket hosts only on Unix targets.
            #[cfg(unix)]
            Host::Unix(p) => p.to_string_lossy().into_owned(),
        })
        .unwrap_or_else(|| "localhost".to_string());
    let key = PoolKey {
        host,
        port: config.get_ports().first().copied().unwrap_or(5432),
        db: config.get_dbname().unwrap_or("").to_string(),
        user: config.get_user().unwrap_or("").to_string(),
        sslmode: tls.mode.as_str().to_string(),
        sslrootcert: tls.root_cert.clone(),
    };
    let password = config
        .get_password()
        .map(|bytes| String::from_utf8_lossy(bytes).into_owned());
    Ok(Dsn {
        config,
        key,
        password,
        tls,
    })
}

/// Whether every host of `config` is this machine: a loopback name or
/// address, or a Unix socket.
fn is_local(config: &PgConfig) -> bool {
    config.get_hosts().iter().all(|host| match host {
        Host::Tcp(host) => matches!(host.as_str(), "localhost" | "127.0.0.1" | "::1" | "[::1]"),
        #[cfg(unix)]
        Host::Unix(_) => true,
    })
}

/// What an `sslmode` leaves open to someone on the network between here and
/// the server; `None` for one that verifies the server.
fn exposure(tls: &TlsSettings) -> Option<&'static str> {
    match tls.mode {
        SslMode::Disable => Some("connections are not encrypted"),
        SslMode::Prefer => Some(
            "connections are encrypted only if the server offers TLS, and the server is not \
             verified",
        ),
        SslMode::Require if tls.root_cert.is_none() => {
            Some("connections are encrypted, but the server is not verified")
        }
        SslMode::Require | SslMode::VerifyCa | SslMode::VerifyFull => None,
    }
}

/// A pool and the one way to connect to its database: the pool's
/// connections, a connection beside it ([`Self::connect_apart`]) and a
/// cancel request all follow the DSN's TLS settings.
pub struct DbPool {
    pool: Pool,
    config: PgConfig,
    connector: Arc<Connector>,
}

impl Deref for DbPool {
    type Target = Pool;

    fn deref(&self) -> &Pool {
        &self.pool
    }
}

impl std::fmt::Debug for DbPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The driver's `Debug` of a config leaves the password out.
        f.debug_struct("DbPool")
            .field("config", &self.config)
            .field("status", &self.pool.status())
            .finish()
    }
}

impl DbPool {
    /// A connection outside the pool, for work that must not wait for a
    /// pooled one. The caller polls the driver beside its statements, so
    /// dropping both closes the socket.
    pub(crate) async fn connect_apart(&self) -> Result<(Client, Driver), tokio_postgres::Error> {
        self.connector.connect(&self.config).await
    }

    pub(crate) fn connector(&self) -> &Arc<Connector> {
        &self.connector
    }
}

/// Opens the pool's connections through its [`Connector`].
struct PoolConnect(Arc<Connector>);

type Connecting<'a> = std::pin::Pin<
    Box<
        dyn std::future::Future<Output = Result<(Client, JoinHandle<()>), tokio_postgres::Error>>
            + Send
            + 'a,
    >,
>;

impl deadpool_postgres::Connect for PoolConnect {
    fn connect(&self, config: &PgConfig) -> Connecting<'_> {
        let config = config.clone();
        Box::pin(async move {
            let (client, driver) = self.0.connect(&config).await?;
            let task = tokio::spawn(async move {
                if let Err(e) = driver.await {
                    tracing::warn!(error = %e, "postgis: a pooled connection failed");
                }
            });
            Ok((client, task))
        })
    }
}

struct PoolEntry {
    pool: Arc<DbPool>,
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
    ) -> Result<Arc<DbPool>, RegistryError> {
        if size.get() > HARD_POOL_CAP {
            return Err(RegistryError::SizeCapped { size: size.get() });
        }
        let Dsn {
            config,
            key,
            password,
            tls,
        } = normalize_dsn(dsn)?;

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
                    pool_key = %key.label(),
                    database = %key.database(),
                    existing_size = entry.size_used,
                    requested_size = size.get(),
                    "pool already built; first-caller-wins on size. For max-wins, pre-compute max per DSN before get_or_create."
                );
            }
            return Ok(entry.pool.clone());
        }

        if let Some(exposed) = exposure(&tls).filter(|_| !is_local(&config)) {
            tracing::warn!(
                pool_key = %key.label(),
                database = %key.database(),
                sslmode = %key.sslmode,
                "postgis: {exposed}; sslmode=verify-full protects both. Without it, reach the \
                 database over a private network, a VPN or an SSH tunnel"
            );
        }

        let config = with_connect_timeout(config);
        let create = create_timeout(&config);
        let pool = Arc::new(build_pool(
            config,
            &tls,
            size.get() as usize,
            Some(POOL_WAIT_TIMEOUT),
            create,
        )?);
        // The one place that says which database a `/metrics` label is.
        tracing::info!(
            pool_key = %key.label(),
            database = %key.database(),
            sslmode = %key.sslmode,
            max_size = size.get(),
            "postgis: connection pool created; pool_key is its label on /metrics unless \
             pool_label is set"
        );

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
    pub fn seed(&mut self, dsn: &str, pool: Arc<DbPool>) -> Result<(), RegistryError> {
        let Dsn { key, password, .. } = normalize_dsn(dsn)?;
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
    mut config: PgConfig,
    tls: &TlsSettings,
    max_size: usize,
    wait: Option<Duration>,
    create: Duration,
) -> Result<DbPool, RegistryError> {
    let connector = Arc::new(Connector::new(tls, &mut config)?);
    // Recycling is `Fast` — no SQL probe on checkout. Session
    // limits (statement_timeout, lock_timeout) are enforced via
    // `ALTER ROLE meteocore_ro SET ...` (see crate README). A
    // `Custom(SET ...)` recycle query would only run *between*
    // checkouts, not on the first use of a freshly-connected
    // client, leaving a window where the timeouts aren't in effect.
    let mgr_config = ManagerConfig {
        recycling_method: RecyclingMethod::Fast,
    };
    let manager = deadpool_postgres::Manager::from_connect(
        config.clone(),
        PoolConnect(Arc::clone(&connector)),
        mgr_config,
    );
    // The timeouts need the runtime: deadpool times them on it.
    let pool = Pool::builder(manager)
        .max_size(max_size)
        .runtime(Runtime::Tokio1)
        .wait_timeout(wait)
        .create_timeout(Some(create))
        .build()
        .map_err(|e| RegistryError::PoolBuild(e.to_string()))?;
    Ok(DbPool {
        pool,
        config,
        connector,
    })
}

/// A pool to a database nothing listens on, with room for `max_size`
/// connections: at `0` every checkout waits, for `wait` or for good.
#[cfg(test)]
pub(crate) fn test_pool(max_size: usize, wait: Option<Duration>) -> DbPool {
    let dsn = normalize_dsn("postgres://user:pw@127.0.0.1:1/db").expect("test DSN");
    build_pool(dsn.config, &dsn.tls, max_size, wait, CONNECT_TIMEOUT).expect("test pool")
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
        let config = |dsn: &str| with_connect_timeout(normalize_dsn(dsn).unwrap().config);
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
        let dsn = normalize_dsn(&format!("postgres://u:p@127.0.0.1:{port}/d")).unwrap();
        let create = Duration::from_millis(50);
        let pool = build_pool(dsn.config, &dsn.tls, 1, Some(POOL_WAIT_TIMEOUT), create).unwrap();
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
        let Dsn {
            key, password: pw, ..
        } = normalize_dsn("postgres://alice:secret@db.example.com:5433/weather").unwrap();
        assert_eq!(key.host, "db.example.com");
        assert_eq!(key.port, 5433);
        assert_eq!(key.db, "weather");
        assert_eq!(key.user, "alice");
        assert_eq!(pw.as_deref(), Some("secret"));
    }

    #[test]
    fn normalize_default_port() {
        let key = normalize_dsn("postgres://alice@db.example.com/weather")
            .unwrap()
            .key;
        assert_eq!(key.port, 5432);
    }

    #[test]
    fn normalize_sslmode_default_is_prefer() {
        // tokio-postgres default SslMode is Prefer.
        let key = normalize_dsn("postgres://alice@db.example.com/weather")
            .unwrap()
            .key;
        assert_eq!(key.sslmode, "prefer");
    }

    #[test]
    fn normalize_sslmode_override() {
        let key = normalize_dsn("postgres://alice@db.example.com/weather?sslmode=require")
            .unwrap()
            .key;
        assert_eq!(key.sslmode, "require");
    }

    /// Two collections that trust different CAs, or verify differently, never
    /// share a pool: the first one's check would stand for both.
    #[test]
    fn tls_settings_are_part_of_the_key() {
        let key = |params: &str| {
            normalize_dsn(&format!("postgres://alice@h/d?{params}"))
                .unwrap()
                .key
        };
        let full = key("sslmode=verify-full&sslrootcert=/ca/a.pem");
        assert_eq!(full.sslmode, "verify-full");
        assert_eq!(full, key("sslrootcert=/ca/a.pem&sslmode=verify-full"));
        assert_ne!(full, key("sslmode=verify-full&sslrootcert=/ca/b.pem"));
        assert_ne!(full, key("sslmode=verify-ca&sslrootcert=/ca/a.pem"));
        assert_ne!(full, key("sslmode=verify-full"));
        assert_eq!(full.to_string(), "alice@h:5432/d");
    }

    /// An address given without a name is the host: in the key, where two
    /// addresses used to share one, and for TLS.
    #[test]
    fn an_address_without_a_host_names_the_server() {
        let dsn = normalize_dsn("hostaddr=192.0.2.7 dbname=d user=u").unwrap();
        assert_eq!(dsn.key.host, "192.0.2.7");
        assert_eq!(dsn.config.get_hosts(), [Host::Tcp("192.0.2.7".into())]);
        let named = normalize_dsn("host=db.example.com hostaddr=192.0.2.7 dbname=d").unwrap();
        assert_eq!(named.key.host, "db.example.com");
        assert_eq!(named.config.get_hosts().len(), 1);
    }

    /// The warning at load says what the mode leaves open, and only the
    /// modes that verify the server leave nothing.
    #[test]
    fn a_mode_that_does_not_verify_says_what_is_exposed() {
        let exposed = |params: &str| {
            exposure(
                &normalize_dsn(&format!("postgres://u@db.example.com/d{params}"))
                    .unwrap()
                    .tls,
            )
        };
        assert!(exposed("?sslmode=disable")
            .unwrap()
            .contains("not encrypted"));
        assert!(exposed("")
            .unwrap()
            .contains("only if the server offers TLS"));
        assert!(exposed("?sslmode=require")
            .unwrap()
            .contains("not verified"));
        assert_eq!(exposed("?sslmode=require&sslrootcert=/ca.pem"), None);
        assert_eq!(exposed("?sslmode=verify-ca&sslrootcert=/ca.pem"), None);
        assert_eq!(exposed("?sslmode=verify-full"), None);
        let local = |dsn: &str| is_local(&normalize_dsn(dsn).unwrap().config);
        assert!(local("postgres://u@localhost/d"));
        assert!(!local("postgres://u@localhost,db.example.com/d"));
        #[cfg(unix)]
        assert!(local("host=/var/run/postgresql dbname=d"));
    }

    /// A CA file that cannot be read fails the load instead of connecting
    /// unverified.
    #[test]
    fn an_unreadable_root_certificate_fails_the_pool() {
        let error = PoolRegistry::new()
            .get_or_create(
                "postgres://u:s3cret@h/d?sslmode=verify-full&sslrootcert=/nonexistent/ca.pem",
                nz(1),
            )
            .unwrap_err();
        assert!(matches!(error, RegistryError::Tls(TlsError::RootCert(_))));
        let shown = error.to_string();
        assert!(shown.contains("sslrootcert"));
        // Neither the password nor the path: `/health` shows the error.
        assert!(!shown.contains("s3cret") && !shown.contains("/nonexistent"));
    }

    #[test]
    fn pool_key_equality_ignores_password_identity() {
        // Two DSNs with the same identity but different passwords produce the
        // same PoolKey (password tracked separately).
        let Dsn {
            key: k1,
            password: p1,
            ..
        } = normalize_dsn("postgres://alice:p1@h/d").unwrap();
        let Dsn {
            key: k2,
            password: p2,
            ..
        } = normalize_dsn("postgres://alice:p2@h/d").unwrap();
        assert_eq!(k1, k2);
        assert_ne!(p1, p2);
    }

    /// The label is pinned: another one would start new series on `/metrics`
    /// for every deployment.
    #[test]
    fn a_pool_label_is_stable_and_follows_the_whole_key() {
        let label = |dsn: &str| normalize_dsn(dsn).unwrap().key.label();
        let base = label("postgres://alice:s@db.example.com:5432/obs");
        assert_eq!(base, "ffd51d52a2d3");
        assert_eq!(base, label("postgres://alice:other@db.example.com/obs"));
        for other in [
            "postgres://bob:s@db.example.com/obs",
            "postgres://alice:s@db2.example.com/obs",
            "postgres://alice:s@db.example.com:5433/obs",
            "postgres://alice:s@db.example.com/obs2",
            "postgres://alice:s@db.example.com/obs?sslmode=disable",
        ] {
            assert_ne!(base, label(other), "{other}");
        }
    }

    /// The log ties a label to its database once, when the pool is built,
    /// and names neither the user nor the password.
    #[test]
    fn a_new_pool_logs_its_label_once() {
        #[derive(Clone, Default)]
        struct Log(Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Log {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        // A second, silent subscriber for good: with only one in the process,
        // another test's thread reaching the callsite first turns it off.
        let _ = tracing::subscriber::set_global_default(
            tracing_subscriber::fmt()
                .with_max_level(tracing::level_filters::LevelFilter::OFF)
                .finish(),
        );
        let log = Log::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        let dsn = "postgres://alice:s3cret@db.example.com/obs";
        tracing::subscriber::with_default(subscriber, || {
            let mut registry = PoolRegistry::new();
            registry.get_or_create(dsn, nz(4)).unwrap();
            registry.get_or_create(dsn, nz(4)).unwrap();
        });
        let text = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
        let created: Vec<&str> = text
            .lines()
            .filter(|line| line.contains("connection pool created"))
            .collect();
        assert_eq!(created.len(), 1, "{text}");
        let label = normalize_dsn(dsn).unwrap().key.label();
        assert!(created[0].contains(&label), "{text}");
        assert!(created[0].contains("db.example.com:5432/obs"), "{text}");
        assert!(
            !text.contains("alice") && !text.contains("s3cret"),
            "{text}"
        );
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
