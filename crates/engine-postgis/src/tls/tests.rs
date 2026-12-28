use super::*;
use crate::pool::normalize_dsn;
use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair};
use rustls::pki_types::PrivatePkcs8KeyDer;
use std::net::SocketAddr;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_rustls::TlsAcceptor;

// ─── DSN parsing ────────────────────────────────────────────────────────────

fn settings(dsn: &str) -> (TlsSettings, String) {
    take_ssl_params(dsn).unwrap_or_else(|e| panic!("{dsn}: {e}"))
}

#[test]
fn every_mode_is_read_as_libpq_reads_it() {
    let file = || RootCert::File("/ca.pem".into());
    for (params, mode, verify) in [
        ("", SslMode::Prefer, Verify::Nothing),
        ("sslmode=", SslMode::Prefer, Verify::Nothing),
        ("sslmode=disable", SslMode::Disable, Verify::Nothing),
        ("sslmode=prefer", SslMode::Prefer, Verify::Nothing),
        ("sslmode=require", SslMode::Require, Verify::Nothing),
        (
            "sslmode=require&sslrootcert=/ca.pem",
            SslMode::Require,
            Verify::Chain(file()),
        ),
        (
            "sslmode=verify-ca&sslrootcert=/ca.pem",
            SslMode::VerifyCa,
            Verify::Chain(file()),
        ),
        (
            "sslmode=verify-full&sslrootcert=/ca.pem",
            SslMode::VerifyFull,
            Verify::ChainAndHost(file()),
        ),
        (
            "sslmode=verify-full",
            SslMode::VerifyFull,
            Verify::ChainAndHost(RootCert::System),
        ),
        (
            "sslrootcert=system",
            SslMode::VerifyFull,
            Verify::ChainAndHost(RootCert::System),
        ),
    ] {
        let (url, _) = settings(&format!("postgres://u:p@h/d?{params}"));
        assert_eq!((url.mode, &url.verify), (mode, &verify), "{params}");
        if params != "sslmode=" {
            let (pairs, _) = settings(&format!("host=h dbname=d {}", params.replace('&', " ")));
            assert_eq!((pairs.mode, &pairs.verify), (mode, &verify), "{params}");
        }
    }
}

/// A setting that asks for more than it would get is an error, and one the
/// engine does not implement is named.
#[test]
fn what_cannot_be_honoured_is_refused() {
    for (params, says) in [
        ("sslmode=allow", "sslmode=allow is not supported"),
        ("sslmode=verify_full", "disable, prefer, require, verify-ca"),
        ("sslmode=Require", "disable, prefer, require, verify-ca"),
        ("sslmode=verify-ca", "needs sslrootcert"),
        ("sslrootcert=/ca.pem", "set sslmode=verify-full"),
        (
            "sslmode=prefer&sslrootcert=/ca.pem",
            "set sslmode=verify-full",
        ),
        (
            "sslmode=disable&sslrootcert=/ca.pem",
            "set sslmode=verify-full",
        ),
        (
            "sslmode=verify-ca&sslrootcert=system",
            "needs sslmode=verify-full",
        ),
        (
            "sslmode=require&sslrootcert=system",
            "needs sslmode=verify-full",
        ),
        (
            "sslmode=verify-full&sslcert=/c.pem",
            "sslcert is not supported",
        ),
        (
            "sslmode=verify-full&sslkey=/k.pem",
            "sslkey is not supported",
        ),
        (
            "sslmode=verify-full&sslcrl=/crl.pem",
            "sslcrl is not supported",
        ),
    ] {
        for dsn in [
            format!("postgres://u:s3cret@h/d?{params}"),
            format!("host=h password=s3cret {}", params.replace('&', " ")),
        ] {
            let error = normalize_dsn(&dsn).expect_err(&dsn).to_string();
            assert!(error.contains(says), "{dsn}: {error}");
            assert!(!error.contains("s3cret"), "{error}");
        }
    }
    let mut config = PgConfig::new();
    config.ssl_negotiation(SslNegotiation::Direct);
    let (prefer, _) = settings("postgres://h/d");
    assert!(matches!(
        Connector::new(&prefer, &mut config),
        Err(TlsError::DirectWithoutTls)
    ));
}

/// Only the TLS parameters leave the DSN: whatever else it holds reaches
/// the driver's parser as written.
#[test]
fn the_rest_of_the_dsn_is_untouched() {
    for (dsn, rest) in [
        (
            "postgres://u:p@h:1/d?application_name=x&sslmode=verify-full&connect_timeout=2",
            "postgres://u:p@h:1/d?application_name=x&connect_timeout=2",
        ),
        ("postgresql://h/d?sslmode=disable", "postgresql://h/d"),
        // A raw `?` in a password, and one that spells a parameter.
        (
            "postgres://u:a?sslmode=allow&b@h/d?sslmode=require",
            "postgres://u:a?sslmode=allow&b@h/d",
        ),
        ("postgres://h/d?%73slmode=require", "postgres://h/d"),
        ("postgres://h/d?garbage", "postgres://h/d?garbage"),
        (
            r"host=h password='a b\' sslmode=allow' sslmode = require user=u",
            r"host=h password='a b\' sslmode=allow' user=u",
        ),
        (r"password=a\ b sslmode='disable'", r"password=a\ b"),
        ("host=h password='open", "host=h password='open"),
        ("", ""),
    ] {
        assert_eq!(settings(dsn).1, rest, "{dsn}");
    }
    let (tls, _) = settings("postgres://h/d?sslmode=verify-full&sslrootcert=/a%20b/ca.pem");
    assert_eq!(tls.root_cert.as_deref(), Some("/a b/ca.pem"));
    let (tls, _) = settings("host=h sslmode=verify-full sslrootcert='/a b/ca.pem'");
    assert_eq!(tls.root_cert.as_deref(), Some("/a b/ca.pem"));
}

// ─── Handshakes with a server of this test's own ────────────────────────────

/// How the server answers the driver's `SSLRequest`.
#[derive(Clone, Copy, PartialEq)]
enum Offers {
    /// `N`: no TLS.
    Nothing,
    Tls,
    /// `S`, then closes: TLS that cannot be set up.
    BrokenTls,
}

/// What reached the server on one connection: the startup message or a
/// cancel request, and whether it came encrypted.
#[derive(Debug, PartialEq)]
struct Arrived {
    encrypted: bool,
    cancel: bool,
}

/// A PostgreSQL server's side of opening a connection, no further. Every
/// message after TLS negotiation is reported: with `require` and stronger
/// none may arrive unencrypted.
struct Server {
    port: u16,
    arrived: mpsc::UnboundedReceiver<Arrived>,
}

const SSL_REQUEST: u32 = 80_877_103;
const CANCEL_REQUEST: u32 = 80_877_102;

async fn message<S: AsyncRead + Unpin>(stream: &mut S) -> std::io::Result<(u32, Vec<u8>)> {
    let len = stream.read_u32().await?;
    let code = stream.read_u32().await?;
    let mut body = vec![0; len as usize - 8];
    stream.read_exact(&mut body).await?;
    Ok((code, body))
}

async fn greet<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    encrypted: bool,
    arrived: mpsc::UnboundedSender<Arrived>,
    first: Option<u32>,
) -> std::io::Result<()> {
    let code = match first {
        Some(code) => code,
        None => message(&mut stream).await?.0,
    };
    let cancel = code == CANCEL_REQUEST;
    let _ = arrived.send(Arrived { encrypted, cancel });
    if cancel {
        return Ok(());
    }
    // AuthenticationOk, BackendKeyData, ReadyForQuery.
    let mut hello = vec![b'R', 0, 0, 0, 8, 0, 0, 0, 0];
    hello.extend([b'K', 0, 0, 0, 12, 0, 0, 0, 1, 0, 0, 0, 2]);
    hello.extend([b'Z', 0, 0, 0, 5, b'I']);
    stream.write_all(&hello).await?;
    stream.flush().await?;
    let _ = stream.read(&mut [0; 64]).await;
    Ok(())
}

impl Server {
    async fn start(offers: Offers, tls: &rustls::ServerConfig) -> Self {
        let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let (sender, arrived) = mpsc::unbounded_channel();
        let acceptor = TlsAcceptor::from(Arc::new(tls.clone()));
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let (sender, acceptor) = (sender.clone(), acceptor.clone());
                tokio::spawn(Self::answer(stream, offers, acceptor, sender));
            }
        });
        Self { port, arrived }
    }

    async fn answer(
        mut stream: TcpStream,
        offers: Offers,
        acceptor: TlsAcceptor,
        arrived: mpsc::UnboundedSender<Arrived>,
    ) -> std::io::Result<()> {
        let (code, _) = message(&mut stream).await?;
        if code != SSL_REQUEST {
            return greet(stream, false, arrived, Some(code)).await;
        }
        match offers {
            Offers::Nothing => {
                stream.write_all(b"N").await?;
                greet(stream, false, arrived, None).await
            }
            Offers::BrokenTls => stream.write_all(b"S").await,
            Offers::Tls => {
                stream.write_all(b"S").await?;
                greet(acceptor.accept(stream).await?, true, arrived, None).await
            }
        }
    }

    /// Open a connection as a pool with these DSN parameters does: what
    /// arrived at the server, or the error.
    async fn connect(&mut self, host: &str, params: &str) -> Result<Vec<Arrived>, String> {
        let dsn = format!("postgres://u:p@{host}:{}/d?{params}", self.port);
        let mut dsn = normalize_dsn(&dsn).unwrap();
        let connector = Connector::new(&dsn.tls, &mut dsn.config).unwrap();
        let result = connector.connect(&dsn.config).await;
        // A cancel request takes the connection's own way.
        let result = match result {
            Ok((client, driver)) => {
                drop(driver);
                connector.cancel(&client.cancel_token()).await
            }
            Err(e) => Err(e),
        };
        let mut arrived = Vec::new();
        match result {
            Ok(()) => {
                while arrived.len() < 2 {
                    arrived.push(self.arrived.recv().await.unwrap());
                }
                Ok(arrived)
            }
            Err(e) => {
                assert!(self.arrived.try_recv().is_err(), "nothing follows {e}");
                // As the log has it: the driver's `Display` leaves out the cause.
                Err(format!("{e:?}"))
            }
        }
    }
}

/// A CA of this test's own, its certificate in a file, and a server
/// certificate it signed for `localhost`.
struct Pki {
    server: rustls::ServerConfig,
    ca_file: tempfile::NamedTempFile,
    other_ca_file: tempfile::NamedTempFile,
}

fn pki() -> Pki {
    let ca = |name: &str| {
        let mut params = CertificateParams::new(vec![]).unwrap();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, name);
        CertifiedIssuer::self_signed(params, KeyPair::generate().unwrap()).unwrap()
    };
    let file = |pem: String| {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        std::io::Write::write_all(&mut file, pem.as_bytes()).unwrap();
        file
    };
    let (trusted, other) = (ca("trusted"), ca("other"));
    let key = KeyPair::generate().unwrap();
    let certificate = CertificateParams::new(vec!["localhost".to_string()])
        .unwrap()
        .signed_by(&key, &trusted)
        .unwrap();
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let server = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![certificate.der().clone()],
            PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
        )
        .unwrap();
    Pki {
        server,
        ca_file: file(trusted.pem()),
        other_ca_file: file(other.pem()),
    }
}

/// The connection and its cancel request, both `encrypted` or neither.
fn both(encrypted: bool) -> Vec<Arrived> {
    [false, true]
        .map(|cancel| Arrived { encrypted, cancel })
        .into()
}

#[tokio::test]
async fn a_server_with_tls_is_reached_as_the_mode_says() {
    let pki = pki();
    let mut server = Server::start(Offers::Tls, &pki.server).await;
    let ca = pki.ca_file.path().display();
    let other = pki.other_ca_file.path().display();

    for (host, params, encrypted) in [
        ("localhost", "sslmode=disable".to_string(), false),
        ("localhost", String::new(), true),
        ("localhost", "sslmode=require".into(), true),
        // The certificate names `localhost` alone.
        ("127.0.0.1", "sslmode=require".into(), true),
        (
            "127.0.0.1",
            format!("sslmode=require&sslrootcert={ca}"),
            true,
        ),
        (
            "127.0.0.1",
            format!("sslmode=verify-ca&sslrootcert={ca}"),
            true,
        ),
        (
            "localhost",
            format!("sslmode=verify-full&sslrootcert={ca}"),
            true,
        ),
    ] {
        let arrived = server.connect(host, &params).await;
        assert_eq!(arrived, Ok(both(encrypted)), "{host} {params}");
    }

    for (host, params, says) in [
        (
            "127.0.0.1",
            format!("sslmode=verify-full&sslrootcert={ca}"),
            "NotValidForName",
        ),
        (
            "localhost",
            format!("sslmode=verify-full&sslrootcert={other}"),
            "UnknownIssuer",
        ),
        (
            "localhost",
            format!("sslmode=verify-ca&sslrootcert={other}"),
            "UnknownIssuer",
        ),
        (
            "localhost",
            format!("sslmode=require&sslrootcert={other}"),
            "UnknownIssuer",
        ),
    ] {
        let error = server.connect(host, &params).await.expect_err(&params);
        assert!(error.contains(says), "{host} {params}: {error}");
    }
}

/// Only `prefer` goes on in plaintext, whether the server offers no TLS or
/// fails at it; the stronger modes send nothing past the negotiation.
#[tokio::test]
async fn only_prefer_goes_on_without_tls() {
    let pki = pki();
    let ca = pki.ca_file.path().display();
    for offers in [Offers::Nothing, Offers::BrokenTls] {
        let mut server = Server::start(offers, &pki.server).await;
        for params in ["", "sslmode=prefer", "sslmode=disable"] {
            let arrived = server.connect("localhost", params).await;
            assert_eq!(arrived, Ok(both(false)), "{params}");
        }
        for params in [
            "sslmode=require".to_string(),
            format!("sslmode=verify-ca&sslrootcert={ca}"),
            format!("sslmode=verify-full&sslrootcert={ca}"),
        ] {
            let error = server
                .connect("localhost", &params)
                .await
                .expect_err(&params);
            assert!(error.contains("kind: Tls"), "{params}: {error}");
        }
    }
}

#[test]
fn a_root_file_must_hold_certificates() {
    let error = |content: &str| {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        std::io::Write::write_all(&mut file, content.as_bytes()).unwrap();
        roots(&RootCert::File(file.path().into()))
            .unwrap_err()
            .to_string()
    };
    assert!(error("").contains("no PEM certificate"));
    assert!(
        error("-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n")
            .contains("sslrootcert cannot be used")
    );
}
