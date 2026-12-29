//! Payload retrieval: inline content first, HTTPS download otherwise.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use ds_core::redact;
use futures::StreamExt;
use tokio::sync::Semaphore;
use url::Url;

use crate::payload::{decode_inline, verify_integrity, Payload, PayloadSource, Verification};
use crate::policy::{CheckedResolver, ResolveError};
use crate::status::{DropReason, Status};
use crate::{DownloadPolicy, Notification, Wis2Error};

/// Per-request timeout.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Concurrent downloads per fetcher (a firehose subscription with link-only
/// notifications must not open hundreds of sockets).
pub const CONCURRENCY: usize = 8;
/// How long a downloaded body is remembered by URL. MeteoAlarm publishes one
/// notification per alert × info × area, all pointing at the same CAP XML;
/// the cache turns those into one download.
const URL_CACHE_TTL: Duration = Duration::from_secs(60);
/// Most bodies the URL cache remembers.
const URL_CACHE_MAX: usize = 256;
/// Most body bytes the URL cache remembers in all. The documents a burst of
/// notifications shares are kilobytes each, so this keeps the cache
/// proportional to them rather than to [`URL_CACHE_MAX`] × the download cap;
/// a body larger than this is not remembered.
const URL_CACHE_MAX_BYTES: usize = 32 * 1024 * 1024;

pub struct Fetcher {
    client: reqwest::Client,
    policy: DownloadPolicy,
    max_bytes: u64,
    limiter: Arc<Semaphore>,
    cache: Mutex<UrlCache>,
    status: Arc<Status>,
}

/// Downloaded bodies remembered by URL for [`URL_CACHE_TTL`]: at most
/// `max_entries` of them and `max_bytes` in all, the oldest leaving first.
/// Expired bodies are dropped whenever the cache is used, on every insert,
/// lookup and [`Fetcher::resolve`], so the bodies of a burst do not outlive
/// the TTL waiting for the cache to fill.
struct UrlCache {
    entries: HashMap<String, (Instant, Bytes)>,
    /// The URLs of `entries`, oldest first.
    order: VecDeque<String>,
    /// The bytes of the bodies in `entries`.
    bytes: usize,
    max_entries: usize,
    max_bytes: usize,
}

impl UrlCache {
    fn new(max_entries: usize, max_bytes: usize) -> Self {
        UrlCache {
            entries: HashMap::new(),
            order: VecDeque::new(),
            bytes: 0,
            max_entries,
            max_bytes,
        }
    }

    /// The body remembered for `href`, unless it has expired by `now`.
    fn get(&mut self, href: &str, now: Instant) -> Option<Bytes> {
        self.expire(now);
        self.entries.get(href).map(|(_, body)| body.clone())
    }

    /// Remember `body` for `href` as of `now`, which is never before the
    /// previous insert's, making room by dropping the oldest bodies.
    fn insert(&mut self, href: &str, body: Bytes, now: Instant) {
        self.expire(now);
        self.remove(href);
        if body.len() > self.max_bytes || self.max_entries == 0 {
            return;
        }
        while self.entries.len() >= self.max_entries || body.len() > self.max_bytes - self.bytes {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.forget(&oldest);
        }
        self.bytes += body.len();
        self.order.push_back(href.to_string());
        self.entries.insert(href.to_string(), (now, body));
    }

    /// Drop every body older than [`URL_CACHE_TTL`] at `now`.
    fn expire(&mut self, now: Instant) {
        while let Some(oldest) = self.order.front() {
            let live = self
                .entries
                .get(oldest)
                .is_some_and(|(at, _)| now.saturating_duration_since(*at) < URL_CACHE_TTL);
            if live {
                break;
            }
            if let Some(oldest) = self.order.pop_front() {
                self.forget(&oldest);
            }
        }
    }

    fn remove(&mut self, href: &str) {
        if self.entries.contains_key(href) {
            self.order.retain(|url| url != href);
            self.forget(href);
        }
    }

    /// Drop `href`'s body from `entries`, keeping `bytes` in step.
    fn forget(&mut self, href: &str) {
        if let Some((_, body)) = self.entries.remove(href) {
            self.bytes -= body.len();
        }
    }
}

impl Fetcher {
    pub fn new(
        policy: DownloadPolicy,
        max_bytes: u64,
        status: Arc<Status>,
    ) -> Result<Self, Wis2Error> {
        Self::with_resolver(policy, max_bytes, status, CheckedResolver::system())
    }

    fn with_resolver(
        policy: DownloadPolicy,
        max_bytes: u64,
        status: Arc<Status>,
        resolver: CheckedResolver,
    ) -> Result<Self, Wis2Error> {
        // The address check is the resolver's, so nothing may connect past
        // it: no redirect to an IP literal, and no proxy (reqwest would take
        // one from the environment), which resolves names on its own.
        let client = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .dns_resolver(Arc::new(resolver))
            .user_agent(concat!("MeteoCore/", env!("CARGO_PKG_VERSION"), " (wis2)"))
            .build()
            .map_err(|e| Wis2Error::Config(format!("http client: {}", redact::error_chain(&e))))?;
        Ok(Fetcher {
            client,
            policy,
            max_bytes,
            limiter: Arc::new(Semaphore::new(CONCURRENCY)),
            cache: Mutex::new(UrlCache::new(URL_CACHE_MAX, URL_CACHE_MAX_BYTES)),
            status,
        })
    }

    pub fn policy(&self) -> &DownloadPolicy {
        &self.policy
    }

    /// Produce the data object a notification describes: decode inline
    /// content when present, otherwise download the canonical link. Applies
    /// the size cap and, when the notification carries an `integrity` block,
    /// verifies the checksum. Records drop reasons on `Status` on failure.
    /// Every call also drops the expired bodies of the URL cache, so they are
    /// released on a stream that downloads nothing more.
    pub async fn resolve(&self, n: &Notification) -> Result<Payload, Wis2Error> {
        self.expire_cached();
        let result = self.resolve_inner(n).await;
        if let Err(e) = &result {
            self.status.record_dropped(match e {
                Wis2Error::Policy(_) => DropReason::Policy,
                Wis2Error::Integrity(_) => DropReason::Integrity,
                Wis2Error::TooLarge(_) => DropReason::Size,
                Wis2Error::Decode(_) => DropReason::Decode,
                _ => DropReason::Download,
            });
        }
        result
    }

    async fn resolve_inner(&self, n: &Notification) -> Result<Payload, Wis2Error> {
        let (bytes, source, media_type) = if let Some(content) = &n.content {
            (
                decode_inline(content, self.max_bytes)?,
                PayloadSource::Inline,
                None,
            )
        } else {
            let link = n.canonical_link().ok_or_else(|| {
                Wis2Error::Download("no inline content and no canonical/update link".into())
            })?;
            if let Some(len) = link.length {
                if len > self.max_bytes {
                    return Err(Wis2Error::TooLarge(format!(
                        "link declares {len} bytes (cap {})",
                        self.max_bytes
                    )));
                }
            }
            let bytes = self.download(&link.href).await?;
            (
                bytes,
                PayloadSource::Downloaded(link.href.clone()),
                link.media_type.clone(),
            )
        };
        let verified = match &n.integrity {
            Some(i) => match verify_integrity(i, &bytes)? {
                Verification::Verified => Some(true),
                Verification::Unsupported => {
                    self.status.record_integrity_unverified();
                    None
                }
            },
            None => None,
        };
        Ok(Payload {
            bytes,
            source,
            media_type,
            verified,
        })
    }

    /// Download an arbitrary URL under the policy (used for the data link and
    /// for auxiliary links such as MeteoAlarm's `rel=geometry`). Cached by
    /// URL for [`URL_CACHE_TTL`].
    pub async fn download(&self, href: &str) -> Result<Bytes, Wis2Error> {
        if let Some(b) = self.cached(href) {
            return Ok(b);
        }
        let url = self.policy.check_static(href)?;
        let _permit = self
            .limiter
            .acquire()
            .await
            .map_err(|_| Wis2Error::Download("fetcher closed".into()))?;
        let result = self.get_bounded(&url).await;
        // A host refused for its addresses was never asked for anything: it
        // is counted as a policy drop, not as a failed download.
        if !matches!(result, Err(Wis2Error::Policy(_))) {
            self.status.record_download(result.is_ok());
        }
        let bytes = result?;
        self.remember(href, bytes.clone());
        Ok(bytes)
    }

    async fn get_bounded(&self, url: &Url) -> Result<Bytes, Wis2Error> {
        // The link may be signed: messages leave out its query (#1609).
        let shown = redact::url(url.as_str());
        let resp = self
            .client
            .get(url.clone())
            .send()
            .await
            .map_err(|e| send_error(&shown, e))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(Wis2Error::Download(format!("'{shown}': HTTP {status}")));
        }
        if let Some(len) = resp.content_length() {
            if len > self.max_bytes {
                return Err(Wis2Error::TooLarge(format!(
                    "'{shown}': Content-Length {len} exceeds cap {}",
                    self.max_bytes
                )));
            }
        }
        let mut buf = BytesMut::new();
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| {
                Wis2Error::Download(format!(
                    "'{shown}': body: {}",
                    redact::error_chain(&e.without_url())
                ))
            })?;
            if (buf.len() + chunk.len()) as u64 > self.max_bytes {
                return Err(Wis2Error::TooLarge(format!(
                    "'{shown}': body exceeds cap {}",
                    self.max_bytes
                )));
            }
            buf.extend_from_slice(&chunk);
        }
        Ok(buf.freeze())
    }

    fn cache(&self) -> std::sync::MutexGuard<'_, UrlCache> {
        self.cache.lock().unwrap_or_else(|e| e.into_inner())
    }

    // Each reads the clock under the lock, so inserts see it in order.
    fn cached(&self, href: &str) -> Option<Bytes> {
        let mut cache = self.cache();
        cache.get(href, Instant::now())
    }

    fn remember(&self, href: &str, bytes: Bytes) {
        let mut cache = self.cache();
        cache.insert(href, bytes, Instant::now());
    }

    fn expire_cached(&self) {
        let mut cache = self.cache();
        cache.expire(Instant::now());
    }
}

/// A request that got no answer, for the link `shown`: a policy rejection
/// when its host has no address a download may connect to.
fn send_error(shown: &str, error: reqwest::Error) -> Wis2Error {
    let error = error.without_url();
    let mut source = std::error::Error::source(&error);
    while let Some(cause) = source {
        match cause.downcast_ref::<ResolveError>() {
            Some(e @ ResolveError::NotPublic(_)) => {
                return Wis2Error::Policy(format!("'{shown}': {e}"))
            }
            Some(e @ ResolveError::Dns(_)) => {
                return Wis2Error::Download(format!("'{shown}': {e}"))
            }
            None => source = cause.source(),
        }
    }
    Wis2Error::Download(format!("'{shown}': {}", redact::error_chain(&error)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notification::parse_notification;
    use crate::test_util::fixture;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn fetcher() -> Fetcher {
        Fetcher::new(
            DownloadPolicy::new(vec![]),
            1 << 20,
            Arc::new(Status::new()),
        )
        .unwrap()
    }

    /// A failed download names its link without the signature (#1609),
    /// whichever part of the exchange failed.
    #[tokio::test]
    async fn a_failed_download_does_not_repeat_the_links_signature() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut fetcher = fetcher();
        fetcher.client = reqwest::Client::new();
        fetcher.max_bytes = 4;
        for answer in [
            None,
            Some("HTTP/1.1 403 Forbidden\r\ncontent-length: 0\r\n\r\n"),
            Some("HTTP/1.1 200 OK\r\ncontent-length: 9\r\n\r\n"),
            // The body ends early.
            Some("HTTP/1.1 200 OK\r\ncontent-length: 4\r\n\r\nab"),
            Some("HTTP/1.1 200 OK\r\nconnection: close\r\n\r\nabcdef"),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let served = tokio::spawn(async move {
                // Without an answer the connection just closes.
                let (mut socket, _) = listener.accept().await.unwrap();
                if let Some(answer) = answer {
                    let _ = socket.read(&mut [0; 4096]).await;
                    let _ = socket.write_all(answer.as_bytes()).await;
                }
            });
            let url = Url::parse(&format!("http://{address}/x.bufr?sig=s3cret")).unwrap();
            let error = fetcher.get_bounded(&url).await.unwrap_err().to_string();
            served.abort();
            assert!(
                error.contains(&format!("'http://{address}/x.bufr'")) && !error.contains("s3cret"),
                "{answer:?}: {error}"
            );
        }
    }

    /// A connection that fails says why, which reqwest's own message leaves
    /// to its sources (#16).
    #[tokio::test]
    async fn a_refused_connection_is_named_as_the_cause() {
        let mut fetcher = fetcher();
        fetcher.client = reqwest::Client::builder().no_proxy().build().unwrap();
        // A port nothing listens on: bound, then released.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let url = Url::parse(&format!("http://{address}/x.bufr?sig=s3cret")).unwrap();
        let error = fetcher.get_bounded(&url).await.unwrap_err().to_string();
        assert!(
            error.contains("os error") && !error.contains("s3cret"),
            "{error}"
        );
    }

    /// A listener on loopback answering every connection with `answer`, and
    /// how many it has had.
    async fn answering(answer: &'static str) -> (u16, Arc<AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let connections = Arc::new(AtomicUsize::new(0));
        let count = connections.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                count.fetch_add(1, Ordering::SeqCst);
                let _ = socket.read(&mut [0; 4096]).await;
                let _ = socket.write_all(answer.as_bytes()).await;
            }
        });
        (port, connections)
    }

    fn resolving(resolver: CheckedResolver) -> Fetcher {
        let policy = DownloadPolicy::new(vec![]);
        Fetcher::with_resolver(policy, 1 << 20, Arc::new(Status::new()), resolver).unwrap()
    }

    const OK: &str = "HTTP/1.1 200 OK\r\ncontent-length: 4\r\nconnection: close\r\n\r\nBUFR";

    /// The connection goes to the address the check passed, from the one
    /// lookup it makes: a second answer is never asked for, and an address
    /// refused beside it is never tried.
    #[tokio::test]
    async fn a_download_connects_to_the_address_that_was_checked() {
        let (port, connections) = answering(OK).await;
        let lookups = Arc::new(AtomicUsize::new(0));
        let count = lookups.clone();
        let lookup = move |host: &str| {
            assert_eq!(host, "gc.example.org");
            Ok(match count.fetch_add(1, Ordering::SeqCst) {
                0 => vec!["127.0.0.2".parse().unwrap(), "127.0.0.1".parse().unwrap()],
                _ => vec!["127.0.0.2".parse().unwrap()],
            })
        };
        // Stands in for `is_public`: a test can listen only on loopback.
        let f = resolving(CheckedResolver::new(lookup, |ip| {
            ip.to_string() == "127.0.0.1"
        }));
        let url = Url::parse(&format!("http://gc.example.org:{port}/x.bufr")).unwrap();
        assert_eq!(&f.get_bounded(&url).await.unwrap()[..], b"BUFR");
        assert_eq!(lookups.load(Ordering::SeqCst), 1);
        assert_eq!(connections.load(Ordering::SeqCst), 1);
        // The name now answers the other address: refused, not connected to.
        let error = f.get_bounded(&url).await.unwrap_err();
        assert!(matches!(error, Wis2Error::Policy(_)), "{error}");
        assert_eq!(connections.load(Ordering::SeqCst), 1);
    }

    /// DNS rebinding: a name that answered a public address answers a
    /// private one when the download connects. Nothing reaches it, and the
    /// notification is a policy drop, not a failed download.
    #[tokio::test]
    async fn a_name_rebound_to_a_private_address_is_refused() {
        let (port, connections) = answering(OK).await;
        let answers = Arc::new(Mutex::new(vec!["127.0.0.1", "8.8.8.8"]));
        let lookup = move |_: &str| {
            let answer = answers.lock().unwrap().pop().unwrap();
            Ok(vec![answer.parse().unwrap()])
        };
        let resolver = CheckedResolver::new(lookup, crate::policy::is_public);
        let name = || "gc.example.org".parse().unwrap();
        let first = reqwest::dns::Resolve::resolve(&resolver, name()).await;
        assert_eq!(first.unwrap().count(), 1);

        let f = resolving(resolver);
        let raw = format!(
            r#"{{"id":"a","type":"Feature","version":"v04","properties":{{"data_id":"d","pubtime":"2026-01-01T00:00:00Z"}},
            "links":[{{"rel":"canonical","href":"https://gc.example.org:{port}/x?sig=s3cret"}}]}}"#
        );
        let n = parse_notification("cache/a/wis2/x/y", raw.as_bytes()).unwrap();
        let error = f.resolve(&n).await.unwrap_err();
        assert!(matches!(error, Wis2Error::Policy(_)), "{error}");
        let error = error.to_string();
        assert!(
            error.contains("gc.example.org") && error.contains("127.0.0.1"),
            "{error}"
        );
        assert!(!error.contains("s3cret"), "{error}");
        assert_eq!(connections.load(Ordering::SeqCst), 0);
        let status = f.status.snapshot();
        assert_eq!(status.dropped(DropReason::Policy), 1);
        assert_eq!(
            (status.downloads_total, status.download_failures_total),
            (0, 0)
        );
    }

    /// A name that does not resolve is a failed download.
    #[tokio::test]
    async fn a_failed_lookup_is_a_failed_download() {
        let lookup = |_: &str| Err(std::io::Error::other("no such host"));
        let f = resolving(CheckedResolver::new(lookup, crate::policy::is_public));
        let error = f
            .download("https://gc.example.org/x?sig=s3cret")
            .await
            .unwrap_err();
        assert!(matches!(error, Wis2Error::Download(_)), "{error}");
        let error = error.to_string();
        assert!(
            error.contains("no such host") && !error.contains("s3cret"),
            "{error}"
        );
        assert_eq!(f.status.snapshot().download_failures_total, 1);
    }

    /// A redirect is an answer without data, never followed: its target,
    /// an IP literal included, would pass by the checks.
    #[tokio::test]
    async fn a_redirect_is_not_followed() {
        let (target, reached) = answering(OK).await;
        let to_target =
            format!("HTTP/1.1 302 Found\r\nlocation: http://127.0.0.1:{target}/\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
        let (port, _) = answering(to_target.leak()).await;
        let lookup = |_: &str| Ok(vec!["127.0.0.1".parse().unwrap()]);
        let f = resolving(CheckedResolver::new(lookup, |_| true));
        let url = Url::parse(&format!("http://gc.example.org:{port}/x")).unwrap();
        let error = f.get_bounded(&url).await.unwrap_err().to_string();
        assert!(error.contains("302"), "{error}");
        assert_eq!(reached.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn inline_content_needs_no_network_and_verifies_sha512() {
        // Captured se-smhi notification (2026-09-12); the digest is the
        // producer's sha512 of the inline BUFR.
        let (topic, raw) = fixture("wnm-se-smhi-synop-inline.json");
        let n = parse_notification(&topic, &raw).unwrap();
        let f = fetcher();
        let p = f.resolve(&n).await.unwrap();
        assert_eq!(p.source, PayloadSource::Inline);
        assert_eq!(p.verified, Some(true));
        assert_eq!(&p.bytes[..4], b"BUFR");
        assert_eq!(p.bytes.len(), 257);
        assert_eq!(f.status.snapshot().downloads_total, 0);
    }

    #[tokio::test]
    async fn corrupted_inline_content_fails_integrity() {
        let (topic, raw) = fixture("wnm-se-smhi-synop-inline.json");
        let mut n = parse_notification(&topic, &raw).unwrap();
        let c = n.content.as_mut().unwrap();
        // Flip one character inside the base64 body.
        let mut v: Vec<u8> = c.value.clone().into_bytes();
        v[40] = if v[40] == b'A' { b'B' } else { b'A' };
        c.value = String::from_utf8(v).unwrap();
        let f = fetcher();
        assert!(matches!(f.resolve(&n).await, Err(Wis2Error::Integrity(_))));
        assert_eq!(f.status.snapshot().dropped(DropReason::Integrity), 1);
    }

    #[tokio::test]
    async fn link_only_notification_is_policy_checked_before_any_request() {
        let raw = r#"{"id":"a","type":"Feature","version":"v04","properties":{"data_id":"d","pubtime":"2026-01-01T00:00:00Z"},
          "links":[{"rel":"canonical","href":"https://169.254.169.254/latest/meta-data","type":"application/bufr"}]}"#;
        let n = parse_notification("cache/a/wis2/x/y", raw.as_bytes()).unwrap();
        let f = fetcher();
        assert!(matches!(f.resolve(&n).await, Err(Wis2Error::Policy(_))));
        assert_eq!(f.status.snapshot().dropped(DropReason::Policy), 1);
        assert_eq!(f.status.snapshot().downloads_total, 0);
    }

    fn body(n: usize) -> Bytes {
        Bytes::from(vec![0u8; n])
    }

    /// The URL cache holds at most its byte budget, whatever its entry cap
    /// allows: the oldest bodies leave first to make room, a body over the
    /// whole budget is not remembered and moves nothing out, and a URL
    /// remembered again replaces its body without counting it twice.
    #[test]
    fn url_cache_holds_at_most_its_byte_budget() {
        let now = Instant::now();
        let mut cache = UrlCache::new(256, 1000);
        for i in 0..4 {
            cache.insert(&format!("u{i}"), body(300), now);
            assert!(cache.bytes <= 1000, "after {} bodies", i + 1);
        }
        assert_eq!(cache.bytes, 900);
        assert!(cache.get("u0", now).is_none(), "the oldest made room");
        for i in 1..4 {
            assert!(cache.get(&format!("u{i}"), now).is_some(), "u{i}");
        }

        cache.insert("whole", body(1001), now);
        assert!(cache.get("whole", now).is_none());
        assert_eq!((cache.entries.len(), cache.bytes), (3, 900));

        cache.insert("u3", body(100), now);
        assert_eq!(
            (cache.entries.len(), cache.order.len(), cache.bytes),
            (3, 3, 700)
        );
    }

    /// The entry cap holds as before, the oldest body leaving first.
    #[test]
    fn url_cache_holds_at_most_its_entries() {
        let now = Instant::now();
        let mut cache = UrlCache::new(2, 1000);
        for href in ["a", "b", "c"] {
            cache.insert(href, body(1), now);
        }
        assert!(cache.get("a", now).is_none());
        assert!(cache.get("b", now).is_some() && cache.get("c", now).is_some());
        assert_eq!((cache.entries.len(), cache.bytes), (2, 2));
    }

    /// Bodies past the TTL are dropped by the next insert or lookup, full
    /// cache or not, so none is held once the TTL has passed.
    #[test]
    fn url_cache_drops_expired_bodies_on_every_use() {
        let t0 = Instant::now();
        let mut cache = UrlCache::new(256, 1 << 20);
        cache.insert("a", body(100), t0);
        cache.insert("b", body(100), t0 + Duration::from_secs(1));
        let just_before = t0 + URL_CACHE_TTL - Duration::from_millis(1);
        assert!(cache.get("a", just_before).is_some(), "within the TTL");

        let later = t0 + URL_CACHE_TTL;
        cache.insert("c", body(100), later);
        assert!(cache.get("a", later).is_none());
        assert_eq!(
            (cache.entries.len(), cache.bytes),
            (2, 200),
            "an insert drops the expired body"
        );

        assert!(cache.get("other", later + URL_CACHE_TTL).is_none());
        assert_eq!(
            (cache.entries.len(), cache.order.len(), cache.bytes),
            (0, 0, 0),
            "a lookup drops the rest"
        );
    }

    /// `resolve` drops the expired bodies too, so a stream of inline
    /// notifications releases what a burst of downloads left, with no
    /// further download.
    #[tokio::test]
    async fn resolving_an_inline_notification_releases_expired_bodies() {
        let f = fetcher();
        let past = Instant::now()
            .checked_sub(URL_CACHE_TTL)
            .expect("the clock has run for a minute");
        {
            let mut cache = f.cache();
            for i in 0..4 {
                cache.insert(&format!("https://gc.example.org/{i}"), body(1024), past);
            }
            assert_eq!(cache.bytes, 4096);
        }
        let (topic, raw) = fixture("wnm-se-smhi-synop-inline.json");
        let n = parse_notification(&topic, &raw).unwrap();
        f.resolve(&n).await.unwrap();
        let cache = f.cache();
        assert_eq!((cache.entries.len(), cache.bytes), (0, 0));
        assert_eq!(f.status.snapshot().downloads_total, 0);
    }

    #[tokio::test]
    async fn declared_length_over_cap_is_rejected_without_a_request() {
        let raw = r#"{"id":"a","type":"Feature","version":"v04","properties":{"data_id":"d","pubtime":"2026-01-01T00:00:00Z"},
          "links":[{"rel":"canonical","href":"https://gc.example.org/x.bufr","length":99999999}]}"#;
        let n = parse_notification("cache/a/wis2/x/y", raw.as_bytes()).unwrap();
        let f = fetcher();
        assert!(matches!(f.resolve(&n).await, Err(Wis2Error::TooLarge(_))));
        assert_eq!(f.status.snapshot().downloads_total, 0);
    }
}
