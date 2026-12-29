//! TLS with a real server (#531). The handshake rules are unit-tested
//! against a server of their own (`src/tls/tests.rs`); this shows that
//! PostgreSQL's agrees, authentication and channel binding included.

use super::*;
use tokio_postgres::config::Host;

/// The CA that signed the database's certificate for `localhost`; the
/// workflow turns TLS on with it.
const CA_ENV: &str = "MC_TEST_POSTGIS_CA";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_sslmode_reaches_a_server_with_tls() {
    let Some(dsn) = dsn() else {
        return;
    };
    let ca = match std::env::var(CA_ENV) {
        Ok(ca) if !ca.is_empty() => ca,
        _ if std::env::var(REQUIRED_ENV).is_ok_and(|v| v == "1") => {
            panic!("{REQUIRED_ENV}=1 but {CA_ENV} is not set: the TLS test must not skip")
        }
        _ => {
            println!("skipped: set {CA_ENV} to the CA of a database with a localhost certificate");
            return;
        }
    };
    let server: tokio_postgres::Config = dsn.parse().unwrap();
    assert!(matches!(&server.get_hosts()[0], Host::Tcp(_)));
    let quote = |value: &str| format!("'{}'", value.replace('\\', "\\\\").replace('\'', "\\'"));
    let user = server.get_user().unwrap_or("postgres");
    let pool = |host: &str, tls: &str| {
        let dsn = format!(
            "host={host} port={} user={} password={} dbname={} {tls}",
            server.get_ports().first().copied().unwrap_or(5432),
            quote(user),
            quote(std::str::from_utf8(server.get_password().unwrap_or_default()).unwrap()),
            quote(server.get_dbname().unwrap_or(user)),
        );
        PoolRegistry::new()
            .get_or_create(&dsn, NonZeroU32::MIN)
            .unwrap()
    };
    let ca = format!("sslrootcert={}", quote(&ca));
    for (host, tls, encrypted) in [
        ("localhost", "sslmode=disable".to_string(), false),
        ("localhost", String::new(), true),
        ("localhost", "sslmode=require".into(), true),
        ("127.0.0.1", format!("sslmode=verify-ca {ca}"), true),
        ("localhost", format!("sslmode=verify-full {ca}"), true),
    ] {
        let client = pool(host, &tls)
            .get()
            .await
            .unwrap_or_else(|e| panic!("{host} {tls}: {e:?}"));
        let row = client
            .query_one(
                "SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()",
                &[],
            )
            .await
            .unwrap();
        assert_eq!(row.get::<_, bool>(0), encrypted, "{host} {tls}");
    }
    let wrong_name = pool("127.0.0.1", &format!("sslmode=verify-full {ca}"));
    let error = format!("{:?}", wrong_name.get().await.map(drop).unwrap_err());
    assert!(error.contains("NotValidForName"), "{error}");
}
