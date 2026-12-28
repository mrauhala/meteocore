//! MQTT v5 subscription to a WIS2 Global Broker.
//!
//! One [`Subscriber`] = one broker session for one collection. It owns the
//! rumqttc event loop, re-subscribes after every fresh session, parses each
//! `PUBLISH` into a [`Notification`], filters duplicates and hands the rest to
//! a bounded channel. Reconnects with exponential backoff until the engine's
//! [`Shutdown`] fires.
//!
//! Session semantics (see `Wis2Config` docs): `clean_start = false` with a
//! bounded `session_expiry_interval`, so a short reconnect resumes the QoS-1
//! backlog the broker queued meanwhile, while a retired replica's session
//! expires on its own. The client id carries a per-process random suffix so
//! two replicas of the same collection never evict each other.

use std::collections::hash_map::RandomState;
use std::collections::HashSet;
use std::hash::{BuildHasher, Hash, Hasher};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use chrono::Duration as ChronoDuration;
use ds_core::config::Wis2Config;
use ds_core::redact;
use ds_poll::Shutdown;
use rumqttc::v5::mqttbytes::v5::{ConnectReturnCode, Filter, Packet};
use rumqttc::v5::mqttbytes::QoS;
use rumqttc::v5::{AsyncClient, ConnectionError, Event, MqttOptions};
use rumqttc::{TlsConfiguration, Transport};
use tokio::sync::mpsc;

use crate::dedup::{Dedup, Verdict};
use crate::notification::centre_id_of;
use crate::status::{DropReason, Status};
use crate::{parse_notification, Notification, Wis2Error};

/// Channel depth between the broker task and the consumer. When full, the
/// event loop stops reading (the broker queues up to 2000 messages per
/// client) instead of dropping.
pub const CHANNEL_CAPACITY: usize = 1024;
/// Largest MQTT packet accepted (rumqttc defaults to 10 KiB, which would
/// reject a notification with 4 KiB of inline content once JSON overhead is
/// added).
const MAX_PACKET_SIZE: u32 = 1024 * 1024;
const CONNECTION_TIMEOUT_SECS: u64 = 10;
const RECEIVE_MAXIMUM: u16 = 64;
/// Most centres an unreadable checksum is logged for: a topic's centre level
/// is whatever the broker sends.
const MAX_WARNED_CENTRES: usize = 1000;
const BACKOFF_MIN: Duration = Duration::from_secs(1);
const BACKOFF_MAX: Duration = Duration::from_secs(60);

pub struct Subscriber;

/// Resolved, validated connection parameters.
#[derive(Clone)]
pub struct SubscriberOptions {
    pub tls: bool,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: String,
    pub client_id: String,
    pub topics: Vec<String>,
    pub session_expiry_secs: u32,
    pub keep_alive: Duration,
    pub dedup_window: ChronoDuration,
}

/// Prints no password (#1609).
impl std::fmt::Debug for SubscriberOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Exhaustive, so a new field is shown or redacted on purpose.
        let Self {
            tls,
            host,
            port,
            username,
            password: _,
            client_id,
            topics,
            session_expiry_secs,
            keep_alive,
            dedup_window,
        } = self;
        f.debug_struct("SubscriberOptions")
            .field("tls", tls)
            .field("host", host)
            .field("port", port)
            .field("username", username)
            .field("password", &"<redacted>")
            .field("client_id", client_id)
            .field("topics", topics)
            .field("session_expiry_secs", session_expiry_secs)
            .field("keep_alive", keep_alive)
            .field("dedup_window", dedup_window)
            .finish()
    }
}

impl SubscriberOptions {
    /// Build from a validated [`Wis2Config`]. `label` (the collection id)
    /// becomes part of the client id. Reads `password_env` here so a missing
    /// variable is a construction error, not a silent auth failure.
    pub fn from_config(cfg: &Wis2Config, label: &str) -> Result<Self, Wis2Error> {
        let (tls, host, port) = cfg.broker_parts().ok_or_else(|| {
            Wis2Error::Config(format!("invalid broker URL '{}'", redact::url(&cfg.broker)))
        })?;
        let password = match &cfg.password_env {
            Some(var) => std::env::var(var).map_err(|_| {
                Wis2Error::Config(format!(
                    "password_env '{var}' is not set in the environment"
                ))
            })?,
            None => cfg.password.clone(),
        };
        let dedup_window = ds_core::datetime::parse_iso8601_duration(&cfg.dedup_window)
            .map_err(|e| Wis2Error::Config(format!("dedup_window: {e}")))?;
        let prefix = cfg.client_id_prefix.as_deref().unwrap_or("meteocore");
        let label_part: String = label
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '-'
                }
            })
            .take(32)
            .collect();
        Ok(SubscriberOptions {
            tls,
            host,
            port,
            username: cfg.username.clone(),
            password,
            client_id: format!("{prefix}-{label_part}-{}", random_suffix()),
            topics: cfg.topics.iter().map(|t| t.trim().to_string()).collect(),
            session_expiry_secs: cfg.session_expiry_secs,
            keep_alive: Duration::from_secs(cfg.keep_alive_secs.max(1)),
            dedup_window,
        })
    }

    fn mqtt_options(&self) -> Result<MqttOptions, Wis2Error> {
        let mut opts = MqttOptions::new(self.client_id.clone(), self.host.clone(), self.port);
        opts.set_credentials(self.username.clone(), self.password.clone());
        opts.set_keep_alive(self.keep_alive);
        opts.set_connection_timeout(CONNECTION_TIMEOUT_SECS);
        opts.set_max_packet_size(Some(MAX_PACKET_SIZE));
        opts.set_receive_maximum(Some(RECEIVE_MAXIMUM));
        if self.session_expiry_secs == 0 {
            opts.set_clean_start(true);
        } else {
            opts.set_clean_start(false);
            opts.set_session_expiry_interval(Some(self.session_expiry_secs));
        }
        if self.tls {
            opts.set_transport(Transport::Tls(TlsConfiguration::Rustls(tls_config()?)));
        }
        Ok(opts)
    }
}

/// rustls client config with the Mozilla root set compiled in. Built
/// explicitly (rather than rumqttc's default) so a container without
/// `ca-certificates` still connects, and with the `ring` provider named so
/// the process-wide "which CryptoProvider" ambiguity (both `ring` and
/// `aws-lc-rs` are in the dependency graph) cannot panic at connect time.
fn tls_config() -> Result<Arc<rustls::ClientConfig>, Wis2Error> {
    // rustls 0.23.48 deprecated this constructor because *ring* has no
    // post-quantum key exchange. It offers no other way to name the ring
    // provider, whose parts are private; the alternative is another backend,
    // `crypto::aws_lc_rs`.
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let cfg = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .map_err(|e| Wis2Error::Config(format!("tls: {e}")))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(cfg))
}

/// 8 hex chars unique per process (hash of a random per-process seed, the
/// pid and the clock) — no extra dependency needed.
fn random_suffix() -> String {
    let mut h = RandomState::new().build_hasher();
    std::process::id().hash(&mut h);
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
        .hash(&mut h);
    format!("{:08x}", (h.finish() & 0xffff_ffff) as u32)
}

impl Subscriber {
    /// Spawn the broker task on the current runtime (must be the background
    /// poll runtime). Returns the notification receiver; the task ends when
    /// `shutdown` fires or the receiver is dropped.
    pub fn spawn(
        opts: SubscriberOptions,
        label: String,
        shutdown: Arc<Shutdown>,
        status: Arc<Status>,
    ) -> mpsc::Receiver<Notification> {
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        tokio::spawn(async move {
            run(opts, label, shutdown, status, tx).await;
        });
        rx
    }
}

/// What happens to a received `PUBLISH` before the consumer sees it: the
/// topic check, parsing and duplicate suppression, each drop counted.
struct Intake {
    label: String,
    filters: Vec<String>,
    dedup: Dedup,
    status: Arc<Status>,
    /// An off-filter topic was logged at WARN; later ones are counted only.
    warned_topic: bool,
    /// Centres whose unreadable `integrity` block was logged at WARN, at
    /// most [`MAX_WARNED_CENTRES`].
    warned_integrity: HashSet<String>,
}

impl Intake {
    fn new(
        label: String,
        filters: Vec<String>,
        window: ChronoDuration,
        status: Arc<Status>,
    ) -> Self {
        Intake {
            label,
            filters,
            dedup: Dedup::new(window),
            status,
            warned_topic: false,
            warned_integrity: HashSet::new(),
        }
    }

    /// The notification of one received message, unless it is dropped.
    fn accept(&mut self, topic: &str, payload: &[u8]) -> Option<Notification> {
        let (label, status) = (&self.label, &self.status);
        status.record_received();
        // Every decision downstream is bound to the topic's centre, so a
        // topic nobody subscribed to must not reach one.
        if !self.filters.iter().any(|f| topic_matches(f, topic)) {
            status.record_dropped(DropReason::Topic);
            if !std::mem::replace(&mut self.warned_topic, true) {
                tracing::warn!(
                    "[{label}] wis2: broker sent a message on {topic:?}, which no topic filter \
                     matches; dropped, and further ones are counted only"
                );
            }
            return None;
        }
        let n = match parse_notification(topic, payload) {
            Ok(n) => n,
            Err(e @ Wis2Error::Integrity(_)) => {
                status.record_dropped(DropReason::Integrity);
                let centre = centre_id_of(topic).unwrap_or_default();
                if self.warned_integrity.len() < MAX_WARNED_CENTRES
                    && self.warned_integrity.insert(centre.clone())
                {
                    tracing::warn!(
                        "[{label}] wis2: dropped message on '{topic}': {e}; further ones from \
                         '{centre}' are counted only"
                    );
                }
                return None;
            }
            Err(e) => {
                status.record_dropped(DropReason::Parse);
                tracing::debug!("[{label}] wis2: dropped message on '{topic}': {e}");
                return None;
            }
        };
        let verdict = self.dedup.accept(&n);
        // Accepting records, and every call may expire entries.
        status.record_dedup(self.dedup.len() as u64, self.dedup.heap_bytes());
        match verdict {
            Verdict::Accept => {}
            Verdict::DuplicateId | Verdict::DuplicateData => {
                status.record_dropped(DropReason::Duplicate);
                return None;
            }
            Verdict::FuturePubtime => {
                status.record_dropped(DropReason::Pubtime);
                tracing::debug!(
                    "[{label}] wis2: dropped {} on '{topic}': pubtime {} is more than {} min ahead",
                    n.data_id,
                    n.pubtime,
                    crate::notification::MAX_PUBTIME_SKEW.num_minutes()
                );
                return None;
            }
        }
        status.record_accepted(n.pubtime.timestamp_millis().max(0) as u64);
        Some(n)
    }
}

/// Whether MQTT topic `filter` matches `topic` (MQTT 5.0 section 4.7): `+`
/// is any one level, a final `#` the level before it and everything below.
/// rumqttc's own `matches` slices the topic's first byte, which panics on a
/// topic that begins with a multi-byte character.
fn topic_matches(filter: &str, topic: &str) -> bool {
    let mut levels = topic.split('/');
    for f in filter.split('/') {
        if f == "#" {
            return true;
        }
        match levels.next() {
            Some(level) if f == "+" || f == level => {}
            _ => return false,
        }
    }
    levels.next().is_none()
}

async fn run(
    opts: SubscriberOptions,
    label: String,
    shutdown: Arc<Shutdown>,
    status: Arc<Status>,
    tx: mpsc::Sender<Notification>,
) {
    let mut intake = Intake::new(
        label.clone(),
        opts.topics.clone(),
        opts.dedup_window,
        status.clone(),
    );
    let mut backoff = BACKOFF_MIN;
    let filters: Vec<Filter> = opts
        .topics
        .iter()
        .map(|t| Filter::new(t.clone(), QoS::AtLeastOnce))
        .collect();

    'connect: loop {
        if shutdown.is_shutdown() {
            break;
        }
        let mqtt_opts = match opts.mqtt_options() {
            Ok(o) => o,
            Err(e) => {
                tracing::error!("[{label}] wis2: cannot build MQTT options: {e}");
                break;
            }
        };
        let (client, mut eventloop) = AsyncClient::new(mqtt_opts, 64);
        tracing::info!(
            "[{label}] wis2: connecting to {}://{}:{} as '{}' ({} topic filter(s))",
            if opts.tls { "mqtts" } else { "mqtt" },
            opts.host,
            opts.port,
            opts.client_id,
            filters.len()
        );

        loop {
            let event = tokio::select! {
                biased;
                _ = shutdown.wait() => {
                    let _ = client.try_disconnect();
                    break 'connect;
                }
                ev = eventloop.poll() => ev,
            };
            match event {
                Ok(Event::Incoming(Packet::ConnAck(ack))) => {
                    if ack.code != ConnectReturnCode::Success {
                        tracing::warn!("[{label}] wis2: broker refused connection: {:?}", ack.code);
                        status.set_disconnected();
                        break;
                    }
                    if status.set_connected() {
                        tracing::info!(
                            "[{label}] wis2: connected (session_present={})",
                            ack.session_present
                        );
                    }
                    backoff = BACKOFF_MIN;
                    if ack.session_present {
                        // Broker kept our subscriptions and the QoS-1 backlog.
                        status.set_subscribed();
                    } else {
                        // `try_*` (sync) — awaiting a client call from the task
                        // that drives the event loop can deadlock on a full
                        // request channel.
                        if let Err(e) = client.try_subscribe_many(filters.clone()) {
                            tracing::warn!("[{label}] wis2: subscribe request failed: {e}");
                            status.set_disconnected();
                            break;
                        }
                    }
                }
                Ok(Event::Incoming(Packet::SubAck(ack))) => {
                    let rejected: Vec<String> = ack
                        .return_codes
                        .iter()
                        .zip(filters.iter())
                        .filter(|(code, _)| {
                            !matches!(
                                code,
                                rumqttc::v5::mqttbytes::v5::SubscribeReasonCode::Success(_)
                            )
                        })
                        .map(|(code, f)| format!("{} ({code:?})", f.path))
                        .collect();
                    if rejected.is_empty() {
                        status.set_subscribed();
                        tracing::info!("[{label}] wis2: subscribed to {} filter(s)", filters.len());
                    } else {
                        tracing::warn!(
                            "[{label}] wis2: broker rejected subscription(s): {}",
                            rejected.join(", ")
                        );
                        if ack.return_codes.len() == rejected.len() {
                            status.set_disconnected();
                            break;
                        }
                        status.set_subscribed();
                    }
                }
                Ok(Event::Incoming(Packet::Publish(publish))) => {
                    let topic = String::from_utf8_lossy(&publish.topic);
                    let Some(n) = intake.accept(&topic, &publish.payload) else {
                        continue;
                    };
                    if tx.send(n).await.is_err() {
                        // Consumer gone (engine dropped) — nothing left to do.
                        let _ = client.try_disconnect();
                        break 'connect;
                    }
                }
                Ok(Event::Incoming(Packet::Disconnect(d))) => {
                    tracing::warn!(
                        "[{label}] wis2: broker sent DISCONNECT: {:?}",
                        d.reason_code
                    );
                    status.set_disconnected();
                    break;
                }
                Ok(_) => {}
                Err(e) => {
                    let transition = status.set_disconnected();
                    match &e {
                        ConnectionError::ConnectionRefused(code) => {
                            tracing::warn!("[{label}] wis2: connection refused: {code:?}");
                        }
                        other if transition => {
                            tracing::warn!("[{label}] wis2: connection lost: {other}");
                        }
                        other => {
                            tracing::debug!("[{label}] wis2: connect attempt failed: {other}");
                        }
                    }
                    break;
                }
            }
        }

        // Backoff before the next session (with jitter from the random suffix
        // so a fleet does not reconnect in lockstep).
        let jitter = Duration::from_millis((random_suffix_u32() % 500) as u64);
        if !shutdown.sleep(backoff + jitter).await {
            break;
        }
        backoff = (backoff * 2).min(BACKOFF_MAX);
    }
    status.set_disconnected();
    tracing::info!("[{label}] wis2: subscriber stopped");
}

fn random_suffix_u32() -> u32 {
    u32::from_str_radix(&random_suffix(), 16).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_output_has_no_password() {
        let config = Wis2Config {
            password: "s3cret".into(),
            ..Wis2Config::default()
        };
        let options = SubscriberOptions::from_config(&config, "alerts").unwrap();
        assert_eq!(options.password, "s3cret");
        let shown = format!("{options:?}");
        assert!(!shown.contains("s3cret"), "{shown}");
    }

    fn cfg(topics: &[&str]) -> Wis2Config {
        Wis2Config {
            topics: topics.iter().map(|s| s.to_string()).collect(),
            ..Wis2Config::default()
        }
    }

    #[test]
    fn options_from_default_config() {
        let o =
            SubscriberOptions::from_config(&cfg(&["cache/a/wis2/se-smhi/#"]), "obs-se").unwrap();
        assert!(o.tls);
        assert_eq!(o.host, "globalbroker.meteo.fr");
        assert_eq!(o.port, 8883);
        assert_eq!(o.username, "everyone");
        assert_eq!(o.password, "everyone");
        assert!(o.client_id.starts_with("meteocore-obs-se-"));
        assert_eq!(o.client_id.len(), "meteocore-obs-se-".len() + 8);
        assert_eq!(o.session_expiry_secs, 900);
        assert_eq!(o.keep_alive, Duration::from_secs(30));
        assert_eq!(o.dedup_window, ChronoDuration::hours(1));
        // Two subscribers in one process get different ids.
        let o2 =
            SubscriberOptions::from_config(&cfg(&["cache/a/wis2/se-smhi/#"]), "obs-se").unwrap();
        assert_ne!(o.client_id, o2.client_id);
        assert!(o.mqtt_options().is_ok());
    }

    #[test]
    fn label_is_sanitised_and_password_env_must_exist() {
        let o = SubscriberOptions::from_config(&cfg(&["cache/a"]), "weird id/with:chars").unwrap();
        assert!(o.client_id.starts_with("meteocore-weird-id-with-chars-"));
        let mut c = cfg(&["cache/a"]);
        c.password_env = Some("DS_WIS2_TEST_UNSET_VAR_XYZ".into());
        assert!(matches!(
            SubscriberOptions::from_config(&c, "x"),
            Err(Wis2Error::Config(_))
        ));
    }

    #[test]
    fn topic_filters_match_by_the_mqtt_rules() {
        for (filter, topic, expected) in [
            (
                "cache/a/wis2/se-smhi/data",
                "cache/a/wis2/se-smhi/data",
                true,
            ),
            (
                "cache/a/wis2/se-smhi/data",
                "cache/a/wis2/se-smhi/data/core",
                false,
            ),
            ("cache/a/wis2/se-smhi/data", "cache/a/wis2/se-smhi", false),
            (
                "cache/a/wis2/se-smhi/data",
                "cache/a/wis2/SE-SMHI/data",
                false,
            ),
            ("cache/a/wis2/+/data", "cache/a/wis2/se-smhi/data", true),
            ("cache/a/wis2/+/data", "cache/a/wis2//data", true),
            ("cache/a/wis2/+/data", "cache/a/wis2/x/y/data", false),
            ("cache/a/wis2/+", "cache/a/wis2", false),
            ("cache/a/#", "cache/a/wis2/se-smhi", true),
            ("cache/a/#", "cache/a", true),
            ("cache/a/#", "cache/ab", false),
            ("cache/a/#", "origin/a/wis2", false),
            ("cache/#", "äö/x", false),
            ("cache/#", "", false),
            ("cache/#", "$SYS/broker", false),
        ] {
            assert_eq!(topic_matches(filter, topic), expected, "{filter} {topic}");
        }
    }

    fn message(id: &str, integrity: &str) -> Vec<u8> {
        format!(
            r#"{{"id":"{id}","type":"Feature","version":"v04","properties":{{"data_id":"{id}","pubtime":"2026-01-01T00:00:00Z"{integrity}}},
            "links":[{{"rel":"canonical","href":"https://gc.example/x"}}]}}"#
        )
        .into_bytes()
    }

    /// Only subscribed topics are taken, whatever the broker sends; the rest
    /// are counted and leave nothing in the duplicate filter.
    #[test]
    fn a_message_on_an_unsubscribed_topic_is_dropped_and_counted() {
        let status = Arc::new(Status::new());
        let filters = vec![
            "cache/a/wis2/se-smhi/#".to_string(),
            "origin/a/wis2/+/data".to_string(),
        ];
        let mut intake = Intake::new(
            "t".into(),
            filters,
            ChronoDuration::hours(1),
            status.clone(),
        );
        for topic in ["cache/a/wis2/fi-fmi/data", "origin/a/wis2/fi-fmi", "é"] {
            assert!(intake.accept(topic, &message("m", "")).is_none(), "{topic}");
        }
        assert_eq!(status.snapshot().dropped(DropReason::Topic), 3);
        assert_eq!(status.snapshot().last_message_age_secs, None);
        assert!(intake.dedup.is_empty());
        for topic in ["cache/a/wis2/se-smhi/data", "origin/a/wis2/fi-fmi/data"] {
            assert!(intake.accept(topic, &message("m", "")).is_some(), "{topic}");
        }
        let snap = status.snapshot();
        assert_eq!(
            (
                snap.messages_received_total,
                snap.dropped_total.iter().sum::<u64>()
            ),
            (5, 3)
        );
    }

    /// An unreadable checksum is an integrity drop that the duplicate filter
    /// does not record, so another cache's sound copy still passes.
    #[test]
    fn an_unreadable_checksum_is_an_integrity_drop() {
        let status = Arc::new(Status::new());
        let filters = vec!["cache/#".to_string()];
        let mut intake = Intake::new(
            "t".into(),
            filters,
            ChronoDuration::hours(1),
            status.clone(),
        );
        let bad = message("m", r#","integrity":{"method":"sha512","value":"%%"}"#);
        for _ in 0..2 {
            assert!(intake.accept("cache/a/wis2/se-smhi/data", &bad).is_none());
        }
        assert_eq!(status.snapshot().dropped(DropReason::Integrity), 2);
        assert_eq!(intake.warned_integrity.len(), 1);
        assert!(intake
            .accept("cache/a/wis2/se-smhi/data", &message("m", ""))
            .is_some());
    }

    #[test]
    fn tls_config_builds() {
        assert!(tls_config().is_ok());
    }
}
