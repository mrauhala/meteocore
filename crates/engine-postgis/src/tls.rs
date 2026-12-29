//! TLS to the database (#531): what a DSN's `sslmode` and `sslrootcert` ask
//! for, and the one way every connection of a pool is opened: the pool's
//! own, the health ping's, the schema validation's and a cancel request's.
//!
//! `sslmode` means what it means to libpq:
//!
//! | `sslmode` | Encrypted | Server verified |
//! |---|---|---|
//! | `disable` | never | no |
//! | `prefer` (default) | when the server offers TLS and the handshake works | no |
//! | `require` | always | against `sslrootcert` when the DSN has one, else no |
//! | `verify-ca` | always | certificate chain, against `sslrootcert` |
//! | `verify-full` | always | chain and host name, against `sslrootcert`, else the system's roots |
//!
//! tokio-postgres knows only the first three and no `sslrootcert`, so
//! [`take_ssl_params`] takes these parameters out of the DSN before it
//! parses the rest. A setting this cannot honour as written is an error at
//! load, never a weaker mode.

use std::borrow::Cow;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use percent_encoding::percent_decode_str;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::{verify_server_cert_signed_by_trust_anchor, WebPkiServerVerifier};
use rustls::crypto::{verify_tls12_signature, verify_tls13_signature, CryptoProvider};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::server::ParsedCertificate;
use rustls::{ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme};
use thiserror::Error;
use tokio_postgres::config::{SslMode as DriverSslMode, SslNegotiation};
use tokio_postgres::tls::{MakeTlsConnect, TlsConnect};
use tokio_postgres::{CancelToken, Client, Config as PgConfig, NoTls};
use tokio_postgres_rustls::MakeRustlsConnect;

/// A DSN's TLS settings that cannot be honoured. Names parameters, never a
/// value of the DSN: `/health` shows it.
#[derive(Debug, Error)]
pub enum TlsError {
    #[error(
        "sslmode is not one of the supported disable, prefer, require, verify-ca and verify-full"
    )]
    UnknownMode,
    #[error(
        "sslmode=allow is not supported: use prefer, or require and stronger for a server that \
         must encrypt"
    )]
    Allow,
    #[error("{0} is not supported: client certificates and revocation lists are not implemented")]
    Unsupported(String),
    #[error(
        "sslmode=verify-ca needs sslrootcert, the CA certificate that signs the server's: without \
         it any server with a public certificate would pass. Use verify-full to check a public \
         certificate by host name"
    )]
    VerifyCaWithoutRoot,
    #[error(
        "sslrootcert asks for a verified server, which this sslmode does not do: set \
         sslmode=verify-full, or verify-ca"
    )]
    RootWithoutVerification,
    #[error("sslrootcert=system needs sslmode=verify-full: any public certificate would pass")]
    SystemRootWithoutHostName,
    #[error("sslnegotiation=direct needs sslmode=require, verify-ca or verify-full")]
    DirectWithoutTls,
    #[error("sslrootcert cannot be used: {0}")]
    RootCert(String),
    #[error(
        "sslmode=verify-full: the system has no CA certificates to verify the server with; set \
         sslrootcert"
    )]
    NoSystemRoots,
    #[error("TLS setup: {0}")]
    Setup(#[from] rustls::Error),
}

/// How a DSN asks to reach the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SslMode {
    Disable,
    Prefer,
    Require,
    VerifyCa,
    VerifyFull,
}

impl SslMode {
    /// The mode's name in a DSN.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Disable => "disable",
            Self::Prefer => "prefer",
            Self::Require => "require",
            Self::VerifyCa => "verify-ca",
            Self::VerifyFull => "verify-full",
        }
    }

    /// What tokio-postgres is told; whom to trust is the connector's.
    fn driver(self) -> DriverSslMode {
        match self {
            Self::Disable => DriverSslMode::Disable,
            Self::Prefer => DriverSslMode::Prefer,
            Self::Require | Self::VerifyCa | Self::VerifyFull => DriverSslMode::Require,
        }
    }
}

/// Where the trusted CA certificates come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RootCert {
    /// `sslrootcert=system`, or `verify-full` without one.
    System,
    /// A PEM file.
    File(PathBuf),
}

/// What is checked of the server's certificate.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Verify {
    Nothing,
    /// The chain, up to one of these roots.
    Chain(RootCert),
    /// The chain and that the certificate names the host.
    ChainAndHost(RootCert),
}

/// The TLS part of a DSN, checked for contradictions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlsSettings {
    pub mode: SslMode,
    /// The DSN's own `sslrootcert`, as written.
    pub root_cert: Option<String>,
    verify: Verify,
}

/// `sslmode` and its companions as a DSN spells them; a repeated one's last
/// value counts, as in the driver.
#[derive(Debug, Default, PartialEq, Eq)]
struct SslParams {
    mode: Option<String>,
    root_cert: Option<String>,
}

impl SslParams {
    /// Take `key`, if it is one of these. An empty value is the unset
    /// parameter, as in libpq.
    fn take(&mut self, key: &str, value: &str) -> Result<bool, TlsError> {
        let set = || (!value.is_empty()).then(|| value.to_string());
        match key {
            "sslmode" => self.mode = set(),
            "sslrootcert" => self.root_cert = set(),
            "sslcert" | "sslkey" | "sslpassword" | "sslcrl" | "sslcrldir" => {
                if set().is_some() {
                    return Err(TlsError::Unsupported(key.to_string()));
                }
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn settings(self) -> Result<TlsSettings, TlsError> {
        let root = self.root_cert.as_deref().map(|root| match root {
            "system" => RootCert::System,
            path => RootCert::File(path.into()),
        });
        let mode = match self.mode.as_deref() {
            Some("disable") => SslMode::Disable,
            Some("prefer") => SslMode::Prefer,
            Some("require") => SslMode::Require,
            Some("verify-ca") => SslMode::VerifyCa,
            Some("verify-full") => SslMode::VerifyFull,
            Some("allow") => return Err(TlsError::Allow),
            Some(_) => return Err(TlsError::UnknownMode),
            // As in libpq.
            None if root == Some(RootCert::System) => SslMode::VerifyFull,
            None => SslMode::Prefer,
        };
        let verify = match (mode, root) {
            (SslMode::VerifyFull, root) => Verify::ChainAndHost(root.unwrap_or(RootCert::System)),
            (_, Some(RootCert::System)) => return Err(TlsError::SystemRootWithoutHostName),
            (SslMode::Disable | SslMode::Prefer, Some(_)) => {
                return Err(TlsError::RootWithoutVerification)
            }
            (SslMode::Require | SslMode::VerifyCa, Some(root)) => Verify::Chain(root),
            (SslMode::VerifyCa, None) => return Err(TlsError::VerifyCaWithoutRoot),
            (SslMode::Disable | SslMode::Prefer | SslMode::Require, None) => Verify::Nothing,
        };
        Ok(TlsSettings {
            mode,
            root_cert: self.root_cert,
            verify,
        })
    }
}

/// Take the TLS parameters out of `dsn`: its settings, and the DSN without
/// them for tokio-postgres to parse. Follows that parser's own reading of a
/// URL and of a `key=value` string; one it would refuse passes through, for
/// it to say what is wrong.
pub fn take_ssl_params(dsn: &str) -> Result<(TlsSettings, String), TlsError> {
    let mut params = SslParams::default();
    let rest = match ["postgres://", "postgresql://"]
        .into_iter()
        .find(|scheme| dsn.starts_with(scheme))
    {
        Some(scheme) => take_from_url(dsn, scheme.len(), &mut params)?,
        None => take_from_key_values(dsn, &mut params)?,
    };
    Ok((params.settings()?, rest))
}

fn take_from_url(dsn: &str, start: usize, params: &mut SslParams) -> Result<String, TlsError> {
    // The credentials run to the first `@` anywhere, so a `?` before it is
    // the password's.
    let host = dsn[start..].find('@').map_or(start, |at| start + at + 1);
    let Some(query) = dsn[host..].find('?').map(|at| host + at) else {
        return Ok(dsn.to_string());
    };
    let decode = |s| -> Cow<'_, str> { percent_decode_str(s).decode_utf8_lossy() };
    let mut kept = Vec::new();
    for param in dsn[query + 1..].split('&') {
        let taken = match param.split_once('=') {
            Some((key, value)) => params.take(&decode(key), &decode(value))?,
            None => false,
        };
        if !taken {
            kept.push(param);
        }
    }
    let server = &dsn[..query];
    Ok(match kept.join("&") {
        kept if kept.is_empty() => server.to_string(),
        kept => format!("{server}?{kept}"),
    })
}

fn take_from_key_values(dsn: &str, params: &mut SslParams) -> Result<String, TlsError> {
    let mut kept = Vec::new();
    let mut left = dsn;
    while let Some((key, value, after)) = key_value(left) {
        if !params.take(key, &value)? {
            kept.push(&left[..left.len() - after.len()]);
        }
        left = after;
    }
    kept.push(left);
    Ok(kept.concat())
}

/// The first `key = value` of a connection string and what follows it;
/// `None` at the end or where the string is malformed.
fn key_value(s: &str) -> Option<(&str, String, &str)> {
    let (key, value) = s.split_once('=')?;
    let key = key.trim();
    if key.is_empty() || key.contains(char::is_whitespace) {
        return None;
    }
    let value = value.trim_start();
    let quoted = value.starts_with('\'');
    let mut out = String::new();
    let mut chars = value.char_indices().skip(usize::from(quoted));
    let end = loop {
        match chars.next() {
            Some((i, '\'')) if quoted => break i + 1,
            Some((i, c)) if !quoted && c.is_whitespace() => break i,
            Some((_, '\\')) => out.extend(chars.next().map(|(_, c)| c)),
            Some((_, c)) => out.push(c),
            None if quoted => return None,
            None => break value.len(),
        }
    };
    Some((key, out, &value[end..]))
}

/// Opens every connection of one pool as its DSN's TLS settings ask.
pub struct Connector {
    mode: SslMode,
    /// `None` for `sslmode=disable`.
    tls: Option<Tls>,
    /// `sslmode=prefer` has logged that it went on without TLS.
    fell_back: AtomicBool,
}

/// A connection's driver: the future that runs its protocol.
pub type Driver = Pin<Box<dyn Future<Output = Result<(), tokio_postgres::Error>> + Send>>;

impl Connector {
    /// Read the CA certificates `settings` needs, and hand `config` the
    /// driver's part.
    pub fn new(settings: &TlsSettings, config: &mut PgConfig) -> Result<Self, TlsError> {
        let direct = config.get_ssl_negotiation() == SslNegotiation::Direct;
        if direct && settings.mode.driver() != DriverSslMode::Require {
            return Err(TlsError::DirectWithoutTls);
        }
        config.ssl_mode(settings.mode.driver());
        let tls = match settings.mode {
            SslMode::Disable => None,
            _ => Some(Tls(MakeRustlsConnect::new(client_config(
                &settings.verify,
                direct,
            )?))),
        };
        Ok(Self {
            mode: settings.mode,
            tls,
            fell_back: AtomicBool::new(false),
        })
    }

    /// Open a connection. The caller polls the driver, or spawns it.
    pub async fn connect(
        &self,
        config: &PgConfig,
    ) -> Result<(Client, Driver), tokio_postgres::Error> {
        let Some(tls) = &self.tls else {
            return plaintext(config).await;
        };
        match config.connect(tls.clone()).await {
            Ok((client, driver)) => Ok((client, Box::pin(driver))),
            Err(e) if self.may_fall_back(&e) => {
                if !self.fell_back.swap(true, Ordering::Relaxed) {
                    tracing::warn!(
                        // `Debug`: the driver's `Display` leaves out the cause.
                        error = ?e,
                        "postgis: TLS failed and sslmode=prefer goes on without it; set \
                         sslmode=verify-full to insist on TLS, or disable to stop trying"
                    );
                }
                plaintext(config).await
            }
            Err(e) => Err(e),
        }
    }

    /// Send the server a cancel request, over a connection opened like the
    /// one it cancels.
    pub async fn cancel(&self, token: &CancelToken) -> Result<(), tokio_postgres::Error> {
        let Some(tls) = &self.tls else {
            return token.cancel_query(NoTls).await;
        };
        match token.cancel_query(tls.clone()).await {
            Err(e) if self.may_fall_back(&e) => token.cancel_query(NoTls).await,
            result => result,
        }
    }

    /// Only `sslmode=prefer`, and only after a failed handshake: a server
    /// that cannot be reached or refuses the login is no reason to retry.
    fn may_fall_back(&self, error: &tokio_postgres::Error) -> bool {
        let cause = std::error::Error::source(error);
        self.mode == SslMode::Prefer && cause.is_some_and(|cause| cause.is::<HandshakeError>())
    }
}

/// Connect without TLS; under `require` and stronger the driver refuses.
async fn plaintext(config: &PgConfig) -> Result<(Client, Driver), tokio_postgres::Error> {
    let (client, driver) = config.connect(NoTls).await?;
    Ok((client, Box::pin(driver)))
}

fn client_config(verify: &Verify, direct: bool) -> Result<ClientConfig, TlsError> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let verifier: Arc<dyn ServerCertVerifier> = match verify {
        Verify::Nothing => Arc::new(WithoutHostName {
            roots: None,
            provider: Arc::clone(&provider),
        }),
        Verify::Chain(root) => Arc::new(WithoutHostName {
            roots: Some(roots(root)?),
            provider: Arc::clone(&provider),
        }),
        Verify::ChainAndHost(root) => {
            let roots = Arc::new(roots(root)?);
            WebPkiServerVerifier::builder_with_provider(roots, Arc::clone(&provider))
                .build()
                .map_err(|e| rustls::Error::General(e.to_string()))?
        }
    };
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    if direct {
        // PostgreSQL 17 refuses a direct handshake that does not name it.
        config.alpn_protocols = vec![b"postgresql".to_vec()];
    }
    Ok(config)
}

fn roots(from: &RootCert) -> Result<RootCertStore, TlsError> {
    let mut store = RootCertStore::empty();
    match from {
        RootCert::System => {
            store.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
            if store.is_empty() {
                return Err(TlsError::NoSystemRoots);
            }
        }
        RootCert::File(path) => {
            let unusable = |reason: String| TlsError::RootCert(reason);
            for certificate in
                CertificateDer::pem_file_iter(path).map_err(|e| unusable(e.to_string()))?
            {
                let certificate = certificate.map_err(|e| unusable(e.to_string()))?;
                store
                    .add(certificate)
                    .map_err(|e| unusable(e.to_string()))?;
            }
            if store.is_empty() {
                return Err(unusable("the file holds no PEM certificate".into()));
            }
        }
    }
    Ok(store)
}

/// Accepts a certificate whatever host it names: one that chains to
/// `roots`, or any without them. The handshake must still prove the server
/// holds the certificate's key, which channel binding relies on.
#[derive(Debug)]
struct WithoutHostName {
    roots: Option<RootCertStore>,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for WithoutHostName {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if let Some(roots) = &self.roots {
            verify_server_cert_signed_by_trust_anchor(
                &ParsedCertificate::try_from(end_entity)?,
                roots,
                intermediates,
                now,
                self.provider.signature_verification_algorithms.all,
            )?;
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let algorithms = &self.provider.signature_verification_algorithms;
        verify_tls12_signature(message, cert, dss, algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let algorithms = &self.provider.signature_verification_algorithms;
        verify_tls13_signature(message, cert, dss, algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// A failed handshake, told apart from the driver's other errors by type.
#[derive(Debug, Error)]
#[error("{0}")]
struct HandshakeError(std::io::Error);

/// [`MakeRustlsConnect`] whose failures are [`HandshakeError`]s.
#[derive(Clone)]
struct Tls(MakeRustlsConnect);

struct TlsHandshake<T>(T);

impl<S> MakeTlsConnect<S> for Tls
where
    MakeRustlsConnect: MakeTlsConnect<S, Error = std::convert::Infallible>,
    <MakeRustlsConnect as MakeTlsConnect<S>>::TlsConnect: TlsConnect<S, Error = std::io::Error>,
    <<MakeRustlsConnect as MakeTlsConnect<S>>::TlsConnect as TlsConnect<S>>::Future: Send + 'static,
{
    type Stream = <MakeRustlsConnect as MakeTlsConnect<S>>::Stream;
    type TlsConnect = TlsHandshake<<MakeRustlsConnect as MakeTlsConnect<S>>::TlsConnect>;
    type Error = std::convert::Infallible;

    fn make_tls_connect(&mut self, host: &str) -> Result<Self::TlsConnect, Self::Error> {
        self.0.make_tls_connect(host).map(TlsHandshake)
    }
}

impl<S, T> TlsConnect<S> for TlsHandshake<T>
where
    T: TlsConnect<S, Error = std::io::Error>,
    T::Future: Send + 'static,
{
    type Stream = T::Stream;
    type Error = HandshakeError;
    type Future = Pin<Box<dyn Future<Output = Result<T::Stream, HandshakeError>> + Send>>;

    fn connect(self, stream: S) -> Self::Future {
        let handshake = self.0.connect(stream);
        Box::pin(async move { handshake.await.map_err(HandshakeError) })
    }
}

#[cfg(test)]
mod tests;
