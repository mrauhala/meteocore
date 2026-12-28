//! Azure Blob containers read with a SAS token from a public token endpoint
//! (#1560), such as the Planetary Computer mirror of ECMWF's open data.
//!
//! Such a container refuses anonymous reads, but its endpoint issues a
//! shared access signature (SAS) token to anyone, valid for about 45
//! minutes. [`SasTokens`] holds the container's token, one for the process
//! per blob service, container and token endpoint, shared by every store on
//! it:
//!
//! - **Renewed ahead**: from [`RENEW_AHEAD`] before the token expires, the
//!   next read starts a renewal in a task of its own and goes on with the
//!   token there is, so no read waits for a renewal or meets an expired
//!   token. A read waits only when there is no token, or one too close to
//!   its end ([`NEED_AHEAD`]) to outlast object_store's retries, which
//!   resend the URL they were given.
//! - **One fetch at a time**: reads that need a token wait for the same
//!   fetch, each under its own budget and deadline. The fetch goes on when
//!   they give up. After a failed one the endpoint is left alone for
//!   [`FETCH_HOLD_OFF`], and reads without a token fail at once meanwhile.
//! - **Fetched as any document**: through a [`crate::build_http_store`] of
//!   the endpoint (`document.rs`), so its host's `Retry-After` and pace hold,
//!   no redirect is followed and the body is capped. It runs on the runtime
//!   of the read that asked for it, and never blocks a thread.
//! - **A failure is `Unavailable`**: a token that cannot be had, and one
//!   the container refuses with a 401 or 403, are a [`SasError`], which
//!   `error.rs` types [`crate::StorageError::Unavailable`], each API's 503,
//!   never a 500. Each logs a WARN, at most one a minute per container. A
//!   refused token is dropped, so the next read fetches another.
//!
//! The token is a secret, if a short-lived one. object_store sends it in the
//! URL's query and keeps such URLs out of its errors; nothing here formats
//! it, `Debug` included, and the container's client follows no redirect,
//! which would carry the URL along in a `Referer`.
//!
//! The container is a bucket of `bucket.rs`: its stores share a throttle, an
//! adaptive limit and request gauges, and Azure's `503 ServerBusy` backs it
//! off as `SlowDown` backs off an S3 bucket.

use std::collections::BTreeMap;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use chrono::{DateTime, Utc};
use ds_core::config::AzureSourceConfig;
use ds_core::error::DataServerError;
use object_store::azure::{AzureCredential, MicrosoftAzureBuilder};
use object_store::client::{
    CredentialProvider, HttpClient, HttpConnector, HttpError, HttpErrorKind, HttpRequest,
    HttpResponse, HttpService,
};
use object_store::path::Path as ObjectPath;
use object_store::ClientOptions;
use reqwest::StatusCode;
use tokio::sync::OwnedMutexGuard;
use tokio::time::Instant;

use crate::retryable::Counted;
use crate::throttle::{Kind, Throttled, WARN_INTERVAL};
use crate::{DataStore, DocumentRequest, FetchBudget};

/// How long before its token expires a container's next read renews it, at
/// most a quarter of the token's life. Room for an endpoint that is down
/// for minutes.
const RENEW_AHEAD: Duration = Duration::from_secs(10 * 60);

/// How long before its token expires a read waits for another, at most an
/// eighth of the token's life: object_store's retries resend the token for
/// as long as the background budget.
const NEED_AHEAD: Duration = FetchBudget::Background.timeout();

/// How long the endpoint is left alone after a failed fetch.
const FETCH_HOLD_OFF: Duration = Duration::from_secs(10);

/// How old a token must be for a refusal to drop it. The refusals of reads
/// sent together are one signal, and a container that refuses a new token
/// refuses the next one as well.
const REFUSABLE_AGE: Duration = Duration::from_secs(30);

/// The most a token document may hold: one is about 500 bytes.
const MAX_TOKEN_BYTES: u64 = 64 * 1024;

/// Why a read of an Azure container has no token it takes. Never holds the
/// token.
#[derive(Debug, Clone, thiserror::Error)]
pub(crate) enum SasError {
    #[error("no SAS token for {container}: {reason}")]
    NoToken { container: String, reason: String },
    #[error("{container} refused its SAS token: {status}")]
    Refused {
        container: String,
        status: StatusCode,
    },
}

impl From<SasError> for object_store::Error {
    fn from(source: SasError) -> Self {
        object_store::Error::Generic {
            store: "MicrosoftAzure",
            source: Box::new(source),
        }
    }
}

/// A token and when to replace it.
#[derive(Clone)]
struct Token {
    credential: Arc<AzureCredential>,
    fetched: Instant,
    renew_at: Instant,
    need_at: Instant,
    expires: Instant,
}

impl Token {
    /// A token fetched `now` that lives `life` from now.
    fn new(credential: AzureCredential, now: Instant, life: Duration) -> Self {
        let expires = now + life;
        Self {
            credential: Arc::new(credential),
            fetched: now,
            renew_at: expires - RENEW_AHEAD.min(life / 4),
            need_at: expires - NEED_AHEAD.min(life / 8),
            expires,
        }
    }
}

#[derive(Default)]
struct State {
    token: Option<Token>,
    /// The last fetch, when it failed: when and why.
    failed: Option<(Instant, String)>,
    warned_at: Option<Instant>,
}

/// What a read does for its token now.
enum Standing {
    /// Take this answer: a token, or why there is none.
    Settled(Result<Arc<AzureCredential>, SasError>),
    /// Take this token, and start a renewal.
    Renew(Arc<AzureCredential>),
    /// Wait for a fetch.
    Need,
}

/// The SAS token of one container, shared by its stores.
pub(crate) struct SasTokens {
    /// The container's label, `host[:port]/container`.
    container: String,
    /// The endpoint's store and the document's path in it.
    endpoint: DataStore,
    path: ObjectPath,
    state: Mutex<State>,
    /// Held by the one fetch in progress.
    fetching: Arc<tokio::sync::Mutex<()>>,
}

impl std::fmt::Debug for SasTokens {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SasTokens")
            .field("container", &self.container)
            .finish_non_exhaustive()
    }
}

/// A container's label and its token endpoint.
type TokenKey = (String, String);

/// Every container's token: held weakly, by its stores.
static TOKENS: LazyLock<Mutex<BTreeMap<TokenKey, Weak<SasTokens>>>> =
    LazyLock::new(Default::default);

impl SasTokens {
    fn new(container: &str, endpoint: DataStore, path: ObjectPath) -> Arc<Self> {
        Arc::new(Self {
            container: container.to_string(),
            endpoint,
            path,
            state: Mutex::default(),
            fetching: Arc::default(),
        })
    }

    /// The tokens of the container labelled `container` from `token_url`:
    /// the ones its stores share.
    fn shared(container: &str, token_url: &str) -> Result<Arc<Self>, DataServerError> {
        let mut all = TOKENS.lock().unwrap_or_else(PoisonError::into_inner);
        let key = (container.to_string(), token_url.to_string());
        if let Some(tokens) = all.get(&key).and_then(Weak::upgrade) {
            return Ok(tokens);
        }
        let (endpoint, path) = crate::build_http_store(token_url)?;
        let tokens = Self::new(container, endpoint, path);
        all.retain(|_, tokens| tokens.strong_count() > 0);
        all.insert(key, Arc::downgrade(&tokens));
        Ok(tokens)
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn standing(&self) -> Standing {
        let state = self.state();
        let now = Instant::now();
        let failed = state
            .failed
            .as_ref()
            .filter(|(at, _)| now < *at + FETCH_HOLD_OFF);
        match (&state.token, failed) {
            (Some(token), _) if now < token.renew_at => {
                Standing::Settled(Ok(token.credential.clone()))
            }
            (Some(token), Some(_)) if now < token.expires => {
                Standing::Settled(Ok(token.credential.clone()))
            }
            (Some(token), None) if now < token.need_at => Standing::Renew(token.credential.clone()),
            (_, Some((_, reason))) => Standing::Settled(Err(SasError::NoToken {
                container: self.container.clone(),
                reason: reason.clone(),
            })),
            (_, None) => Standing::Need,
        }
    }

    /// The container's token, fetched or renewed as the module docs say.
    async fn token(self: &Arc<Self>) -> Result<Arc<AzureCredential>, SasError> {
        match self.standing() {
            Standing::Settled(answer) => return answer,
            Standing::Renew(token) => {
                if let Ok(turn) = self.fetching.clone().try_lock_owned() {
                    // A renewal may have ended since.
                    if matches!(self.standing(), Standing::Renew(_)) {
                        tokio::spawn(self.clone().fetch(turn));
                    }
                }
                return Ok(token);
            }
            Standing::Need => {}
        }
        let turn = self.fetching.clone().lock_owned().await;
        if matches!(self.standing(), Standing::Need) {
            // In its own task: a read dropped at its deadline leaves the
            // fetch to the next one.
            let _ = tokio::spawn(self.clone().fetch(turn)).await;
        }
        match self.standing() {
            Standing::Settled(answer) => answer,
            Standing::Renew(token) => Ok(token),
            Standing::Need => Err(SasError::NoToken {
                container: self.container.clone(),
                reason: "its fetch was cut short".into(),
            }),
        }
    }

    /// Fetch a token and keep it, or why there is none.
    async fn fetch(self: Arc<Self>, _turn: OwnedMutexGuard<()>) {
        let answer = self.request().await;
        let mut state = self.state();
        let now = Instant::now();
        match answer {
            Ok((credential, life)) => {
                state.token = Some(Token::new(credential, now, life));
                state.failed = None;
            }
            Err(reason) => {
                let left = state
                    .token
                    .as_ref()
                    .map(|token| token.expires.saturating_duration_since(now))
                    .filter(|left| !left.is_zero());
                if let Some(warn) = self.warning(&mut state, now) {
                    let then = match left {
                        Some(left) => format!("the one it has expires in {} s", left.as_secs()),
                        None => "its reads fail until there is one".to_string(),
                    };
                    warn(format!("cannot get a new SAS token: {reason}; {then}"));
                }
                state.failed = Some((now, reason));
            }
        }
    }

    /// GET the token document: the token and how long it lives.
    async fn request(&self) -> Result<(AzureCredential, Duration), String> {
        let request = DocumentRequest {
            path: self.path.clone(),
            query: None,
        };
        let document = crate::within(
            FetchBudget::Request,
            None,
            Some(&self.path),
            self.endpoint.document(&request, MAX_TOKEN_BYTES),
        )
        .await
        .map_err(|e| e.to_string())?
        .ok_or("the token endpoint answered 404 Not Found")?;
        let (credential, expiry) = parse(&document.bytes)?;
        match (expiry - Utc::now()).to_std() {
            Ok(life) if !life.is_zero() => Ok((credential, life)),
            _ => Err(format!(
                "the token endpoint's token expired at {expiry}, by this server's clock"
            )),
        }
    }

    /// The container answered a read with `status`, a 401 or 403: drop the
    /// token it refused, unless it is newer than [`REFUSABLE_AGE`].
    fn refused(&self, status: StatusCode) -> SasError {
        let mut state = self.state();
        let now = Instant::now();
        if state
            .token
            .as_ref()
            .is_some_and(|token| now >= token.fetched + REFUSABLE_AGE)
        {
            state.token = None;
        }
        if let Some(warn) = self.warning(&mut state, now) {
            warn(format!("answered {status}: its SAS token was refused"));
        }
        SasError::Refused {
            container: self.container.clone(),
            status,
        }
    }

    /// Logs a WARN about the container, unless one was logged less than
    /// [`WARN_INTERVAL`] ago.
    fn warning(&self, state: &mut State, now: Instant) -> Option<impl FnOnce(String) + use<'_>> {
        if state.warned_at.is_some_and(|at| now < at + WARN_INTERVAL) {
            return None;
        }
        state.warned_at = Some(now);
        Some(
            |message: String| tracing::warn!(store = %self.container, "{}: {message}", self.container),
        )
    }
}

/// The token document an endpoint answers. Its errors must not repeat it.
#[derive(serde::Deserialize)]
struct TokenDocument {
    /// The SAS token: a URL query string, percent-encoded.
    token: String,
    #[serde(rename = "msft:expiry")]
    expiry: Option<String>,
}

/// The credential in a token document, and when it expires: its own `se`
/// (signed expiry) or the document's `msft:expiry`, the earlier.
fn parse(document: &[u8]) -> Result<(AzureCredential, DateTime<Utc>), String> {
    // serde_json's message may quote the document.
    let document: TokenDocument = serde_json::from_slice(document)
        .map_err(|_| "the token endpoint's answer is not a token document")?;
    let mut pairs = Vec::new();
    for pair in document.token.trim_start_matches('?').split('&') {
        let decoded = |text: &str| {
            percent_encoding::percent_decode_str(text)
                .decode_utf8()
                .map(String::from)
                .map_err(|_| "the token endpoint's token is not UTF-8")
        };
        let (key, value) = pair
            .split_once('=')
            .ok_or("the token endpoint's token is not a SAS query string")?;
        pairs.push((decoded(key)?, decoded(value)?));
    }
    if !pairs.iter().any(|(key, _)| key == "sig") {
        return Err("the token endpoint's token has no signature".into());
    }
    let signed = pairs.iter().find(|(key, _)| key == "se").map(|(_, at)| at);
    let expiry = signed
        .into_iter()
        .chain(document.expiry.as_ref())
        .filter_map(|at| DateTime::parse_from_rfc3339(at).ok())
        .min()
        .ok_or("the token endpoint's token names no expiry")?;
    Ok((AzureCredential::SASToken(pairs), expiry.with_timezone(&Utc)))
}

/// object_store's view of [`SasTokens`]: asked for the token once per
/// operation, before its first attempt.
#[derive(Debug)]
struct Credentials(Arc<SasTokens>);

#[async_trait::async_trait]
impl CredentialProvider for Credentials {
    type Credential = AzureCredential;

    async fn get_credential(&self) -> object_store::Result<Arc<AzureCredential>> {
        Ok(self.0.token().await?)
    }
}

/// The container's transport: under its throttle ([`Throttled`]), with a
/// 401 or 403, of a GET, a HEAD or a LIST alike, turned into the
/// [`SasError`] it is. object_store does not retry it.
#[derive(Debug, Clone)]
struct Signed<S> {
    inner: Throttled<Counted<S>>,
    tokens: Arc<SasTokens>,
}

#[async_trait::async_trait]
impl<S: HttpService> HttpService for Signed<S> {
    async fn call(&self, request: HttpRequest) -> Result<HttpResponse, HttpError> {
        let response = self.inner.call(request).await?;
        let status = response.status();
        if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
            let error = self.tokens.refused(status);
            return Err(HttpError::new(HttpErrorKind::Unknown, error));
        }
        Ok(response)
    }
}

impl<S: HttpService + Clone> HttpConnector for Signed<S> {
    fn connect(&self, _options: &ClientOptions) -> object_store::Result<HttpClient> {
        Ok(HttpClient::new(self.clone()))
    }
}

/// Build a `DataStore` on an Azure Blob container read with a SAS token
/// from its token endpoint (#1560). The store has no prefix: callers supply
/// it at query time, as for [`crate::build_s3_store_from_parts`].
///
/// Every store on the container shares its token, one request limit and one
/// back-off (`bucket.rs`). Building it sends nothing: the first read fetches
/// the token. A token that cannot be had, or that the container refuses, is
/// [`DataServerError::Unavailable`] for the reads that need it.
pub fn build_azure_store(source: &AzureSourceConfig) -> Result<DataStore, DataServerError> {
    source
        .check()
        .map_err(|why| DataServerError::Config(format!("Azure source: {why}")))?;
    let endpoint = source.blob_endpoint();
    let base_url = url::Url::parse(&endpoint)
        .map_err(|e| DataServerError::Config(format!("Azure source: invalid endpoint: {e}")))?;
    let client = crate::no_redirect_client(&base_url)?;
    let (label, kind) = container(source);
    let tokens = SasTokens::shared(&label, &source.token_url)?;
    let store = crate::bucket::store(&label, kind, |throttle| {
        let connector = Signed {
            inner: Throttled {
                inner: Counted(crate::listing::Bounded(client)),
                host: throttle.clone(),
            },
            tokens: tokens.clone(),
        };
        let store = MicrosoftAzureBuilder::new()
            .with_account(&source.account)
            .with_container_name(&source.container)
            .with_endpoint(endpoint.clone())
            .with_credentials(Arc::new(Credentials(tokens)))
            .with_retry(crate::S3_RETRY)
            .with_http_connector(connector)
            .build()
            .map_err(|e| {
                DataServerError::Storage(format!("Cannot create Azure store for {label}: {e}"))
            })?;
        Ok(Arc::new(store))
    })?;
    tracing::info!(
        "Azure store: endpoint={endpoint}, container={}",
        source.container
    );
    Ok(store)
}

/// The label of the container of `source`, `host[:port]/container`, and
/// what its throttle governs.
pub(crate) fn container(source: &AzureSourceConfig) -> (String, Kind) {
    let endpoint = source.blob_endpoint();
    let host = crate::traced::authority(&endpoint);
    let path = crate::bucket::endpoint_path(Some(&endpoint));
    (
        format!("{host}/{}", source.container),
        Kind::container(&source.container, &path),
    )
}

#[cfg(test)]
mod tests;
