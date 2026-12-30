use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;

use crate::redact::SourceUrl;

mod cache_size;
mod period;
#[cfg(test)]
mod redaction_tests;
mod station_grid;
mod where_clause;
pub use cache_size::{resolve as resolve_cache_size, CacheSize};
pub use period::{PeriodConfig, RainRateConfig};
pub use station_grid::{
    StationExclusionRule, StationExclusions, StationGridParameter, StationGridParameterOptions,
    StationPropertyValue,
};

#[derive(Debug, Deserialize)]
pub struct ServerConfig {
    pub server: ServerSettings,
    /// Model Context Protocol endpoint (`[mcp]`), disabled unless present and
    /// `enabled = true`. Top-level only, like `[[style_bundles]]`.
    #[serde(default)]
    pub mcp: Option<McpConfig>,
    #[serde(default)]
    pub collections: Vec<CollectionConfig>,
    /// Shared style bundles referenced by collections via `[wms] style_bundle`.
    #[serde(default)]
    pub style_bundles: Vec<StyleBundle>,
    /// Named, reusable colormaps (`[[colormaps]]`). Registered alongside the
    /// built-ins; referencable anywhere a built-in colormap name is accepted
    /// (`[wms] colormap`, styles, parameters, bundle defaults/extras). Only
    /// allowed in the top-level config.toml, like `[[style_bundles]]`.
    #[serde(default)]
    pub colormaps: Vec<ColormapDef>,
    /// Per-parameter default-style override rules (`[[parameter_defaults]]`),
    /// checked before the embedded defaults table (#320). Top-level
    /// config.toml only.
    #[serde(default)]
    pub parameter_defaults: Vec<ParameterDefault>,
    /// Server-wide discovery settings (`[discovery]`, #1356). Top-level
    /// config.toml only: in a collection, `[discovery]` is that
    /// collection's [`DiscoveryConfig`].
    #[serde(default)]
    pub discovery: Option<DiscoverySettings>,
    /// The memory the process may use (`[memory]`, #1312). Top-level
    /// config.toml only.
    #[serde(default)]
    pub memory: Option<MemoryConfig>,
}

/// The top-level `[memory]` table (#1312).
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct MemoryConfig {
    /// The memory the process may use, in MiB: the total the memory plan
    /// fits every cache and budget into. Unset, the plan detects it (a
    /// cgroup limit, else the host's memory). At least
    /// [`MIN_MEMORY_TOTAL_MB`].
    #[serde(default)]
    pub total_mb: Option<u64>,
    /// Whether the plan only reports its sizes or applies them.
    #[serde(default)]
    pub mode: MemoryMode,
    /// `[memory] elastic` (#1314): what the memory governor does with the
    /// moves of memory between caches it weighs at each re-plan tick. Only
    /// with `mode = "auto"`; otherwise nothing moves.
    #[serde(default)]
    pub elastic: ElasticMode,
    /// `[memory.caches]` (#1313): the size of a process-wide cache or
    /// admission budget by its key, the `/metrics` family without its
    /// `_cache` suffix (`metatile`, `pvol_pixel`, `render_budget`, …). A
    /// number of MiB pins it; `{ min, max }` leaves it to the plan within
    /// those bounds. The server rejects an unknown key at load, naming the
    /// valid ones; it wins over the key's `MC_…_MB` variable and `[server]`
    /// alias.
    #[serde(default)]
    pub caches: BTreeMap<String, CacheSize>,
}

/// `[memory] mode` (#1312): what the memory plan does with its sizes.
/// Any other value is a load error.
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum MemoryMode {
    /// Show each planned size next to the configured one; resize nothing.
    #[default]
    Report,
    /// Resize every cache and budget no setting pins to its planned size,
    /// at boot and after every accepted reload.
    Auto,
}

impl MemoryMode {
    /// `report` or `auto`, as the config spells it.
    pub fn as_str(self) -> &'static str {
        match self {
            MemoryMode::Report => "report",
            MemoryMode::Auto => "auto",
        }
    }
}

/// `[memory] elastic` (#1314): elastic memory between caches. Any other
/// value is a load error.
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ElasticMode {
    /// Weigh nothing, propose nothing.
    Off,
    /// Weigh the caches and propose moves at each re-plan tick; resize
    /// nothing.
    #[default]
    Report,
    /// Weigh, propose and apply the moves, through the ledger of what each
    /// cache borrowed and lent.
    Apply,
}

impl ElasticMode {
    /// What it does under `[memory] mode`: as set in `auto`, else off,
    /// since nothing moves while the plan only reports.
    pub fn under(self, mode: MemoryMode) -> ElasticMode {
        match mode {
            MemoryMode::Auto => self,
            MemoryMode::Report => ElasticMode::Off,
        }
    }

    /// `off`, `report` or `apply`, as the config spells it.
    pub fn as_str(self) -> &'static str {
        match self {
            ElasticMode::Off => "off",
            ElasticMode::Report => "report",
            ElasticMode::Apply => "apply",
        }
    }
}

/// The least `[memory] total_mb`: under it the process would not hold its
/// own baseline.
pub const MIN_MEMORY_TOTAL_MB: u64 = 256;

/// The top-level `[discovery]` table.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct DiscoverySettings {
    /// Base URL of the WIS2 Global Discovery Catalogue the collections'
    /// WCMP2 records resolve in (default
    /// [`crate::discovery::DEFAULT_CATALOGUE`]). http(s) only.
    #[serde(default)]
    pub catalogue: Option<crate::discovery::Catalogue>,
}

/// A collection's `[discovery]` table (#1356): what classifies it for
/// discovery. Both keys are optional and validated at load.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct DiscoveryConfig {
    /// The collection's WIS2 topic from the earth-system-discipline level
    /// down, at any depth (`weather/prediction`), served as its `themes`.
    /// It replaces the topics a WIS2 subscription would give.
    #[serde(default)]
    pub wis2_topic: Option<crate::discovery::Wis2Topic>,
    /// The WCMP2 record describing the collection (`urn:wmo:md:…`), linked
    /// as `describedby` in the catalogue of the top-level `[discovery]`.
    #[serde(default)]
    pub wcmp2_record: Option<crate::discovery::RecordId>,
}

/// One `[[parameter_defaults]]` rule: match parameters by exact (normalized)
/// short name and/or substring, and style them with a palette + range. The
/// embedded table in ds-render has the same semantics; config rules run
/// first.
#[derive(Debug, Clone, Deserialize)]
pub struct ParameterDefault {
    /// Exact short-name matches (normalized: lowercase alphanumerics).
    #[serde(default)]
    pub names: Vec<String>,
    /// Substring matches against the normalized short name and title.
    #[serde(default)]
    pub contains: Vec<String>,
    /// Palette name (built-in or `[[colormaps]]`).
    pub colormap: String,
    /// Range when no `unit_ranges` entry matches. With `unit_ranges` set
    /// and no `min`/`max`, an unmatched unit means the rule does not apply.
    pub min: Option<f64>,
    pub max: Option<f64>,
    /// Unit-gated ranges, matched against the parameter's unit in any
    /// spelling ([`crate::units::canonical_unit`]: `unit = "m/s"` matches
    /// `m s-1`, `kg/m^2` matches `kg m-2`).
    #[serde(default)]
    pub unit_ranges: Vec<UnitRange>,
    /// The `contours` style this rule offers next to the default fill
    /// (#1378), unit-gated like `unit_ranges`. Unset, a parameter this rule
    /// claims keeps the built-in table's contours; `contours = []` offers
    /// none.
    #[serde(default)]
    pub contours: Option<Vec<UnitContour>>,
    /// The `contours` style's title (default "Contours").
    #[serde(default)]
    pub contour_title: Option<String>,
}

/// One unit → range entry inside `[[parameter_defaults]]`.
#[derive(Debug, Clone, Deserialize)]
pub struct UnitRange {
    pub unit: String,
    pub min: f64,
    pub max: f64,
}

/// One unit → contour lines entry inside `[[parameter_defaults]]`
/// (`[[parameter_defaults.contours]]`): the fields of a style's `contour`
/// table for a parameter in `unit`.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct UnitContour {
    /// Matched as `unit_ranges` units are, in any spelling.
    pub unit: String,
    pub interval: f64,
    #[serde(default)]
    pub base: f64,
    #[serde(default)]
    pub color: Option<String>,
    #[serde(default)]
    pub width: Option<f64>,
}

#[derive(Deserialize)]
pub struct ServerSettings {
    pub host: String,
    pub port: u16,
    /// External base URL for generating absolute links (e.g. "https://api.example.com").
    /// If not set, defaults to "http://{host}:{port}".
    pub base_url: Option<String>,
    /// Bearer token for admin endpoints (e.g. /admin/collections/reload).
    /// Can also be set via `ADMIN_TOKEN` env var (takes priority), which
    /// keeps it out of a file: a token set here is a WARN at load (#1609).
    /// If neither is set, admin endpoints are disabled (return 403). An
    /// empty or whitespace-only value counts as unset.
    pub admin_token: Option<String>,
    /// Directory containing per-collection `.toml` config files.
    /// Resolved relative to the parent directory of the main config file.
    /// Each file defines one collection using `CollectionConfig` fields directly.
    pub collections_dir: Option<String>,
    /// Directory of palette files loaded as named colormaps (one palette per
    /// file, name = file stem). Supported: `.toml` (`ColormapDef` fields),
    /// GMT `.cpt`, GDAL color-relief `.txt`/`.clr`, SLD `.sld` (ColorMap).
    /// Resolved relative to the parent directory of the main config file,
    /// like `collections_dir`. Re-read on reload.
    #[serde(default)]
    pub colormaps_dir: Option<String>,
    /// Size in MB of the global projected WMS meta-tile (decoded-RGBA) cache
    /// (#202). A single server-wide cache, not per-collection. Currently
    /// consumed only by the WMS GetMap path; api-maps/api-tiles still render
    /// directly and would share this same cache once meta-tiling is extended to
    /// them (follow-up). Unset: [`DEFAULT_METATILE_CACHE_MB`]. Set to `0` to
    /// disable meta-tiling entirely (EPSG:3857/3067/3035 GetMap reverts to a
    /// direct single-shot render), reversible via config reload. An alias of
    /// `[memory.caches] metatile` (#1313), which wins when both are set.
    #[serde(default)]
    pub metatile_cache_mb: Option<u64>,
    /// Size in MB of the rendered-image cache: the encoded images WMS, Maps
    /// and Tiles serve again on a repeated request (#1028). A single
    /// server-wide cache, like `metatile_cache_mb`. Unset (default): the
    /// deprecated per-collection `[wms] rendered_cache_mb`, else
    /// [`DEFAULT_RENDERED_CACHE_MB`], as [`select_rendered_cache_mb`]
    /// decides. `0` disables the cache. A reload re-reads it: a changed size
    /// starts an empty cache, an unchanged one keeps the warm one.
    #[serde(default)]
    pub rendered_cache_mb: Option<u64>,
    /// Watch the config directories for changes and auto-reload — no manual
    /// `POST /admin/collections/reload` needed: `collections_dir` when `.toml`
    /// files are added, edited, or removed, and `colormaps_dir` when palette
    /// files change (#571; any extension — palettes span
    /// .toml/.cpt/.pal/.txt/.clr/.sld). Opt-in; default `false`. Has no effect
    /// unless `collections_dir` or `colormaps_dir` is also set.
    #[serde(default)]
    pub watch_collections_dir: bool,
    /// Debounce window (milliseconds) for the config-directory watcher: rapid
    /// or multi-event file changes (an editor's write-then-rename) within this
    /// window coalesce into a single reload. Default: 500.
    #[serde(default = "default_watch_debounce_ms")]
    pub watch_debounce_ms: u64,
    /// The reverse-proxy forwarding headers each request's absolute
    /// self-link base URL is derived from (#12; see `ds_core::proxy`):
    /// `"x-forwarded"` (`X-Forwarded-Proto`, `-Host`, `-Port`, and `-Prefix`
    /// for a path prefix the proxy stripped, #1403) or `"forwarded"` (RFC
    /// 7239), the family the proxy manages; the other is ignored (#1609).
    /// `true` honours both, `Forwarded` first: deprecated, a WARN at load.
    /// Default `false`: links use the static base URL (`BASE_URL` env >
    /// `[server] base_url` > `http://{host}:{port}`). Set it ONLY when the
    /// server sits behind a trusted proxy that sets/overwrites these
    /// headers, otherwise a client could spoof them.
    #[serde(default)]
    pub trust_proxy_headers: crate::proxy::TrustedProxyHeaders,
    /// Log each request's client address cut to its network (#995): an IPv4
    /// address to its /24, an IPv6 address to its /48
    /// ([`crate::proxy::client_network`]). The full address is never logged.
    /// It is the one the trusted proxy names (`trust_proxy_headers`), else
    /// the connection's peer. Default `false`: the request log has no such
    /// field. Re-read on reload.
    #[serde(default)]
    pub log_client_network: bool,
    /// Render CPU slots shared by WMS, Maps, Tiles and 3D Tiles (#209).
    /// Default (`None`): 2× available CPUs, min 8. Lower it for CPU-bound
    /// deployments, raise it when renders mostly wait on remote reads.
    /// Must be 1..=[`MAX_RENDER_CONCURRENCY`]. Fixed at boot: the slots
    /// survive reloads, so a change needs a restart.
    #[serde(default)]
    pub render_concurrency: Option<usize>,
    /// How many collections the startup load builds at once (#317): the
    /// server serves from boot and publishes each collection once built.
    /// Default 4; must be 1..=[`MAX_STARTUP_CONCURRENCY`]. Read at boot.
    #[serde(default = "default_startup_concurrency")]
    pub startup_concurrency: usize,
    /// How long `GET /health?loaded`, the readiness check, waits for the
    /// startup load (#317), in seconds: 503 while collections load, 200
    /// once every one is built or this long after the load started, so a
    /// single slow source cannot keep a server out of service for good. 0
    /// waits for every collection. Default 300. Read at boot.
    #[serde(default = "default_startup_readiness_grace_secs")]
    pub startup_readiness_grace_secs: u64,
    /// Directory for engine state snapshots (#1000): the file backend of
    /// `ds_core::state::StateStore`. A WIS2-fed CAP collection writes its
    /// alert accumulator under the key `<collection id>.cap`, the file
    /// `<state_dir>/<collection id>.cap.state`, and restores it when the
    /// collection is built, so a restart does not empty the warning set.
    /// WIS2 BUFR (`.bufr`), GRIB (`.grib`) and remote NetCDF (`.netcdf`)
    /// collections keep theirs likewise.
    /// Resolved relative to the parent directory of the main config file,
    /// like `collections_dir`, and created at boot.
    /// Unset (default) = no persistence. Needs a writable mount: a failed
    /// write is a rate-limited WARN, never a load failure. Fixed at boot: a
    /// reload that changes it logs a warning; restart to apply.
    #[serde(default, deserialize_with = "de_trimmed_opt_string")]
    pub state_dir: Option<String>,
    /// An IP address and port of its own for `/metrics` and `/health`, such
    /// as `127.0.0.1:9000` (#586). Set, `/metrics` is served there only and
    /// `/health` on both ports; unset (default), both are on the public
    /// port. [`parse_ops_listen`] reads it. Fixed at boot: a reload that
    /// changes it logs a warning; restart to apply.
    #[serde(default, deserialize_with = "de_trimmed_opt_string")]
    pub ops_listen: Option<String>,
}

/// The address of `[server] ops_listen` or `--ops-listen`.
pub fn parse_ops_listen(value: &str) -> Result<std::net::SocketAddr, String> {
    value.trim().parse().map_err(|_| {
        format!("must be an IP address and a port, such as 127.0.0.1:9000 (got '{value}')")
    })
}

/// Prints no admin token, nor a credential in `base_url` (#1609).
impl std::fmt::Debug for ServerSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Exhaustive, so a new field is shown or redacted on purpose.
        let Self {
            host,
            port,
            base_url,
            admin_token,
            collections_dir,
            colormaps_dir,
            metatile_cache_mb,
            rendered_cache_mb,
            watch_collections_dir,
            watch_debounce_ms,
            trust_proxy_headers,
            log_client_network,
            render_concurrency,
            startup_concurrency,
            startup_readiness_grace_secs,
            state_dir,
            ops_listen,
        } = self;
        f.debug_struct("ServerSettings")
            .field("host", host)
            .field("port", port)
            .field("base_url", &base_url.as_deref().map(crate::redact::url))
            .field("admin_token", &admin_token.as_ref().map(|_| REDACTED))
            .field("collections_dir", collections_dir)
            .field("colormaps_dir", colormaps_dir)
            .field("metatile_cache_mb", metatile_cache_mb)
            .field("rendered_cache_mb", rendered_cache_mb)
            .field("watch_collections_dir", watch_collections_dir)
            .field("watch_debounce_ms", watch_debounce_ms)
            .field("trust_proxy_headers", trust_proxy_headers)
            .field("log_client_network", log_client_network)
            .field("render_concurrency", render_concurrency)
            .field("startup_concurrency", startup_concurrency)
            .field("startup_readiness_grace_secs", startup_readiness_grace_secs)
            .field("state_dir", state_dir)
            .field("ops_listen", ops_listen)
            .finish()
    }
}

/// What a hand-written `Debug` prints for a secret.
const REDACTED: &str = "<redacted>";

/// Upper bound for `[server] startup_concurrency`: more loads at once than
/// this multiply the boot's requests to one store and its memory peak
/// without loading a config any sooner.
pub const MAX_STARTUP_CONCURRENCY: usize = 64;

/// Upper bound for `[server] render_concurrency`. Each slot runs its render
/// on Tokio's blocking pool (512 threads by default); more slots than that
/// cannot run at once and would only wait in the pool while holding a slot.
pub const MAX_RENDER_CONCURRENCY: usize = 512;

impl ServerSettings {
    /// Resolved base URL with no trailing slash.
    ///
    /// Priority: `BASE_URL` env var > config `base_url` field > `http://{host}:{port}`.
    pub fn base_url(&self) -> String {
        if let Ok(url) = std::env::var("BASE_URL") {
            return url.trim_end_matches('/').to_string();
        }
        match &self.base_url {
            Some(url) => url.trim_end_matches('/').to_string(),
            None => format!("http://{}:{}", self.host, self.port),
        }
    }

    /// `state_dir` resolved against the directory of the config file at
    /// `config_path` (an absolute `state_dir` stays as it is).
    pub fn state_dir_path(&self, config_path: &std::path::Path) -> Option<std::path::PathBuf> {
        let dir = self.state_dir.as_deref()?;
        let parent = config_path
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."));
        Some(parent.join(dir))
    }
}

impl ServerConfig {
    /// Build a config for the no-config-file boot path: the server is started
    /// without a `config.toml` (e.g. to be pointed at a directory with no
    /// config — see #411 auto-collections). Host defaults to loopback and port
    /// to 8000; when the port is not pinned by config or `--port`, the binary
    /// auto-scans upward from there for the first free port. Collections and
    /// style bundles start empty and can be added via reload.
    pub fn default_for_auto() -> Self {
        ServerConfig {
            mcp: None,
            server: ServerSettings {
                host: "127.0.0.1".to_string(),
                port: 8000,
                base_url: None,
                admin_token: None,
                collections_dir: None,
                colormaps_dir: None,
                metatile_cache_mb: None,
                rendered_cache_mb: None,
                watch_collections_dir: false,
                watch_debounce_ms: default_watch_debounce_ms(),
                trust_proxy_headers: Default::default(),
                log_client_network: false,
                render_concurrency: None,
                startup_concurrency: default_startup_concurrency(),
                startup_readiness_grace_secs: default_startup_readiness_grace_secs(),
                state_dir: None,
                ops_listen: None,
            },
            collections: Vec::new(),
            style_bundles: Vec::new(),
            colormaps: Vec::new(),
            parameter_defaults: Vec::new(),
            discovery: None,
            memory: None,
        }
    }

    /// `[server]` settings that load but weaken the server's security,
    /// among the warnings [`Self::from_file`] returns (#1609).
    fn security_warnings(&self) -> Vec<String> {
        let mut warnings = Vec::new();
        let token = self.server.admin_token.as_deref();
        if token.is_some_and(|token| !token.trim().is_empty()) {
            warnings.push(
                "[server] admin_token is set in the config file, which is often readable by \
                 others or committed: set the ADMIN_TOKEN environment variable instead. A \
                 later release will refuse the key without an explicit opt-in"
                    .to_string(),
            );
        }
        if self.server.trust_proxy_headers == crate::proxy::TrustedProxyHeaders::Any {
            warnings.push(
                "[server] trust_proxy_headers = true is deprecated: it honours both \
                 X-Forwarded-* and Forwarded, and a proxy that manages one usually passes a \
                 client's own headers of the other through. Name the family your proxy sets: \
                 \"x-forwarded\" or \"forwarded\""
                    .to_string(),
            );
        }
        warnings
    }

    /// One warning per collection id with characters a URL path or a WMS
    /// layer name carries only percent-encoded, among those
    /// [`Self::from_file`] returns (#1534). Such an id loads, since a
    /// deployed config may hold it, and every link encodes it; a client
    /// that builds its own URLs has to as well.
    fn collection_id_warnings(&self) -> Vec<String> {
        self.collections
            .iter()
            .map(|collection| &collection.id)
            .filter(|id| {
                !id.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b))
            })
            .map(|id| {
                format!(
                    "Collection {id:?}: its 'id' has characters other than A-Z, a-z, 0-9, '-', \
                     '.', '_' and '~'. The server's links percent-encode them, and a client \
                     that builds a URL itself must too; prefer an id without them"
                )
            })
            .collect()
    }

    /// What collection descriptions read beyond their collections' configs
    /// (#1356): the configured `[discovery] catalogue`, else the default,
    /// and the records WIS2-fed collections learned, `learned`: the
    /// server's one registry, so every load reads the same.
    pub fn discovery(
        &self,
        learned: std::sync::Arc<crate::discovery::LearnedRecords>,
    ) -> crate::discovery::Discovery {
        crate::discovery::Discovery::new(
            self.discovery
                .as_ref()
                .and_then(|d| d.catalogue.clone())
                .unwrap_or_default(),
        )
        .with_learned(learned)
    }
}

/// Deserialize a keyword list, trimming surrounding whitespace from each entry
/// and dropping exact duplicates (first occurrence wins, order preserved) so
/// `["radar", "radar"]` can't produce doubled chips / `<Keyword>` elements / JSON
/// entries. A padded keyword (e.g. `" radar "`) is trimmed first so the dedup is
/// on the clean value; an all-whitespace entry trims to `""`, which
/// `CollectionConfig::validate` then rejects as a vacuous keyword.
fn de_trimmed_keywords<'de, D>(d: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Vec::<String>::deserialize(d)?;
    let mut seen = std::collections::HashSet::new();
    Ok(raw
        .into_iter()
        .map(|k| k.trim().to_string())
        .filter(|k| seen.insert(k.clone()))
        .collect())
}

/// Deserialize a string, trimming surrounding whitespace — so a padded value
/// (e.g. a license `title = "  CC-BY 4.0  "`) can't render with visible spaces
/// in the JSON link title, WMS `<Title>`, or HTML page.
fn de_trimmed_string<'de, D>(d: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(String::deserialize(d)?.trim().to_string())
}

/// Like [`de_trimmed_string`] but for an optional string (e.g. a license `url`).
fn de_trimmed_opt_string<'de, D>(d: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(d)?.map(|s| s.trim().to_string()))
}

/// [`de_trimmed_opt_string`] for a URL.
fn de_trimmed_opt_url<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<SourceUrl>, D::Error> {
    Ok(de_trimmed_opt_string(d)?.map(SourceUrl::from))
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct CollectionConfig {
    pub id: String,
    pub title: String,
    pub description: String,
    /// Free-text keywords for discovery. Surfaced in the OGC API – Common
    /// collection description (`"keywords"`), the WMS `<KeywordList>`, the HTML
    /// collection cards, and matched by `/collections?q=`. Empty by default.
    /// Each entry is trimmed at load so padding can't leak into chips/`<Keyword>`.
    #[serde(default, deserialize_with = "de_trimmed_keywords")]
    pub keywords: Vec<String>,
    /// License for this collection's data. Surfaced as a `rel="license"` link in
    /// the JSON APIs, a `<Attribution>` element in WMS, and a link in the HTML
    /// cards. Absent by default.
    #[serde(default)]
    pub license: Option<LicenseConfig>,
    /// The data provider to credit (`[attribution]`, #325), who need not be
    /// the operator of this server; the licence states the terms, this the
    /// source. Surfaced as `attribution` in the JSON APIs, before the licence
    /// in the WMS `<Attribution>`, and beside it on the HTML pages. Absent by
    /// default.
    #[serde(default)]
    pub attribution: Option<AttributionConfig>,
    /// WIS2 topic and WCMP2 record (`[discovery]`, #1356), served as the
    /// collection's `themes` and a `describedby` link. Absent by default.
    #[serde(default)]
    pub discovery: Option<DiscoveryConfig>,
    /// Path or URL to the data source. Required for csv/geojson engines.
    /// Optional for geotiff when endpoint+bucket are specified in [geotiff].
    #[serde(default)]
    pub data_path: Option<SourceUrl>,
    #[serde(default = "default_apis")]
    pub apis: Vec<String>,
    #[serde(default = "default_engine_type")]
    pub engine_type: String,
    /// GeoTIFF-specific configuration. Required when engine_type = "geotiff".
    pub geotiff: Option<GeoTiffConfig>,
    /// QueryData-specific configuration. Required when engine_type = "querydata".
    pub querydata: Option<QueryDataConfig>,
    /// GRIB-specific configuration. Required when engine_type = "grib".
    pub grib: Option<GribConfig>,
    /// Zarr-specific configuration. Required when engine_type = "zarr".
    pub zarr: Option<ZarrConfig>,
    /// ODIM_H5 radar-specific configuration. Required when engine_type = "odim".
    pub odim: Option<OdimConfig>,
    /// CAP alert-specific configuration. Required when engine_type = "cap".
    pub cap: Option<CapConfig>,
    /// WMS map rendering configuration. Required when apis contains "wms".
    pub wms: Option<WmsConfig>,
    /// PostGIS-specific configuration. Required when engine_type = "postgis".
    pub postgis: Option<PostgisConfig>,
    /// Nowcast derived-collection configuration. Required when
    /// engine_type = "nowcast".
    pub nowcast: Option<NowcastConfig>,
    /// Station-grid derived-collection configuration. Required when
    /// engine_type = "station-grid".
    pub station_grid: Option<StationGridConfig>,
    /// Period-product derived-collection configuration (#1379). Required
    /// when engine_type = "period".
    #[serde(default)]
    pub period: Option<PeriodConfig>,
    /// BUFR surface-observation engine (`engine_type = "bufr"`).
    pub bufr: Option<BufrConfig>,
    /// CSV engine options (`engine_type = "csv"`, #1204): its station-symbol
    /// map layers' `[csv.map]`. Optional.
    #[serde(default)]
    pub csv: Option<CsvConfig>,
    /// Geostationary satellite imagery (`engine_type = "satellite"`).
    pub satellite: Option<SatelliteConfig>,
    /// CF-NetCDF gridded data (`engine_type = "netcdf"`).
    pub netcdf: Option<NetcdfConfig>,
    /// Preview-SPA-specific tuning (e.g. bound the time slider). Optional.
    pub preview: Option<PreviewConfig>,
    /// Wind speed and direction derived from u/v component pairs (#897,
    /// `ds_core::wind`). Unset or `true` derives them for the engines that
    /// report their components (`grib`, `querydata`, `zarr`, `netcdf`); `false` opts
    /// the collection out. Any other engine type rejects the key at load.
    #[serde(default)]
    pub derive_wind: Option<bool>,
    /// Geopotential height derived from geopotential where the collection
    /// has no height at that level (#948, `ds_core::geopotential`). Unset
    /// or `true` derives it for the engines whose sources identify
    /// geopotential (`grib`, `zarr`, `netcdf`); `false` opts the collection
    /// out. Any other engine type rejects the key at load.
    #[serde(default)]
    pub derive_geopotential_height: Option<bool>,
    /// Relative humidity and dew point derived from their ingredients where
    /// the collection has none at that level (#898, `ds_core::moisture`):
    /// relative humidity from temperature and dew point, dew point from
    /// temperature and relative humidity, and both from temperature and
    /// specific humidity on pressure levels. Unset or `true` derives them
    /// for the engines whose sources identify the ingredients (`grib`,
    /// `querydata`, `zarr`, `netcdf`); `false` opts the collection out. Any
    /// other engine type rejects the key at load.
    #[serde(default)]
    pub derive_humidity: Option<bool>,
    /// Accept this collection's remote sources over plain `http://` (or a
    /// WIS2 broker over `mqtt://`), whose data is neither encrypted nor
    /// authenticated on the way (#1613). Without it such a source logs a
    /// WARN at each load, and in a future release is to be a load error; a loopback host needs none
    /// ([`ServerConfig::plain_http_warnings`]).
    #[serde(default)]
    pub allow_insecure_http: bool,
    /// How often the collection's data normally arrives, an ISO 8601
    /// duration such as `"PT6H"` (#1375). `/metrics` exports it as
    /// `collection_expected_interval_seconds` in place of the spacing the
    /// server measures on the newest timesteps or runs: for a feed whose
    /// spacing is irregular, or which holds a single timestep or run. Only
    /// for the engine types that report a data age
    /// ([`DATA_AGE_ENGINES`]); any other rejects the key at load.
    #[serde(default)]
    pub expected_interval: Option<String>,
}

/// The engine types whose collections report a data age (`/health`
/// `data_age_secs`, `collection_data_age_seconds`, #1007) and the
/// interval their data is expected at (#1375). PVOL radar sites report
/// both too, but the freshness alerts leave them out (#193), so
/// `odim-volume` takes no `expected_interval` and is not listed.
pub const DATA_AGE_ENGINES: [&str; 6] = [
    "geotiff",
    "querydata",
    "bufr",
    "satellite",
    "netcdf",
    "nowcast",
];

/// The engine types whose collections derive wind from u/v components.
pub const DERIVE_WIND_ENGINES: [&str; 4] = ["grib", "querydata", "zarr", "netcdf"];

/// The engine types whose collections derive geopotential height from
/// geopotential: their sources state it by GRIB triple or CF
/// `standard_name`. QueryData does not: FMI's `GeopHeight` (2) holds gpm or
/// m² s⁻² by producer, and no newbase number fixes geopotential's unit.
pub const DERIVE_GEOPOTENTIAL_HEIGHT_ENGINES: [&str; 3] = ["grib", "zarr", "netcdf"];

/// The engine types whose collections derive relative humidity and dew
/// point: their sources identify temperature, dew point and humidity by
/// GRIB triple, CF `standard_name` or FMI parameter number, and state their
/// units.
pub const DERIVE_HUMIDITY_ENGINES: [&str; 4] = ["grib", "querydata", "zarr", "netcdf"];

impl CollectionConfig {
    /// The per-collection cache size keys this collection sets, each named
    /// as config writes it (`[grib] grid_cache_mb`), with its value (#1313).
    pub fn cache_sizes(&self) -> Vec<(&'static str, CacheSize)> {
        let mut sizes = Vec::new();
        let mut push = |key: &'static str, size: Option<CacheSize>| {
            if let Some(size) = size {
                sizes.push((key, size));
            }
        };
        if let Some(geotiff) = &self.geotiff {
            push("[geotiff] tile_cache_mb", geotiff.tile_cache_mb);
        }
        if let Some(grib) = &self.grib {
            push("[grib] grid_cache_mb", grib.grid_cache_mb);
            push("[grib] message_cache_mb", grib.message_cache_mb);
            push("[grib] point_index_cache_mb", grib.point_index_cache_mb);
        }
        if let Some(zarr) = &self.zarr {
            push("[zarr] cache_mb", zarr.cache_mb);
            let decoded = zarr.icechunk.as_ref().and_then(|i| i.decoded_cache_mb);
            push("[zarr.icechunk] decoded_cache_mb", decoded);
        }
        sizes
    }

    /// Whether this collection serves wind derived from u/v components:
    /// on by default for [`DERIVE_WIND_ENGINES`], off with
    /// `derive_wind = false`.
    pub fn derives_wind(&self) -> bool {
        DERIVE_WIND_ENGINES.contains(&self.engine_type.as_str()) && self.derive_wind != Some(false)
    }

    /// Whether this collection serves geopotential height derived from
    /// geopotential: on by default for
    /// [`DERIVE_GEOPOTENTIAL_HEIGHT_ENGINES`], off with
    /// `derive_geopotential_height = false`.
    pub fn derives_geopotential_height(&self) -> bool {
        DERIVE_GEOPOTENTIAL_HEIGHT_ENGINES.contains(&self.engine_type.as_str())
            && self.derive_geopotential_height != Some(false)
    }

    /// Whether this collection serves relative humidity and dew point
    /// derived from their ingredients: on by default for
    /// [`DERIVE_HUMIDITY_ENGINES`], off with `derive_humidity = false`.
    pub fn derives_humidity(&self) -> bool {
        DERIVE_HUMIDITY_ENGINES.contains(&self.engine_type.as_str())
            && self.derive_humidity != Some(false)
    }

    /// The collection's default WebP quality, `[wms] webp_quality`: what a
    /// WebP map or tile request without its own quality is encoded at.
    /// `None` = lossless.
    pub fn webp_quality(&self) -> Option<u8> {
        self.wms.as_ref()?.webp_quality
    }

    /// `expected_interval` as a duration, `None` when unset; validated at
    /// load.
    pub fn expected_interval_override(&self) -> Option<chrono::Duration> {
        crate::datetime::parse_iso8601_duration(self.expected_interval.as_deref()?).ok()
    }
}

/// Configuration for the nowcast derived-collection engine (#522): wraps an
/// already-configured raster collection and serves motion-extrapolated
/// frames with TIME values in the future.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct NowcastConfig {
    /// Collection id of the raster collection to extrapolate. Must be a
    /// non-derived collection defined in the same config (load order is
    /// two-pass: base engines first, then nowcast engines).
    pub source: String,
    /// How far to extrapolate, ISO 8601 duration (default 2 hours).
    #[serde(default = "default_nowcast_horizon")]
    pub horizon: String,
    /// Spacing of the extrapolated timesteps, ISO 8601 duration. Default:
    /// the source's own frame cadence.
    #[serde(default)]
    pub step: Option<String>,
    /// Source frames fetched per generation (motion uses the last pair;
    /// extras are reserved for cross-generation smoothing, #524).
    #[serde(default = "default_nowcast_history_frames")]
    pub history_frames: usize,
    /// How often to check the source for a new frame (seconds).
    #[serde(default = "default_nowcast_poll_interval")]
    pub poll_interval_secs: u64,
    /// Generations retained for `reference_time` pinning / EDR instances.
    #[serde(default = "default_nowcast_max_generations")]
    pub max_generations: usize,
    /// Pixel budget for the working grid; the source's native grid is halved
    /// until it fits (bounds memory and generation cost).
    #[serde(default = "default_nowcast_max_pixels")]
    pub max_pixels: usize,
    /// Echo threshold (physical units, e.g. dBZ) below which a block yields
    /// no motion vector — keeps clutter and empty sky from anchoring the
    /// field.
    #[serde(default = "default_nowcast_min_echo")]
    pub min_echo: f64,
    /// Apply intensity-based growth/decay profiles along the leads (#546,
    /// NowPrecip-2 lineage). Default off — flip per collection once the
    /// object-harness gate has passed for that source.
    #[serde(default)]
    pub growth_decay: bool,
    /// Collection id of a point-event collection (engine-postgis `events`
    /// shape, e.g. lightning strikes) to join onto tracked cells as
    /// per-cell flash counts/rates and a lightning-jump flag (#549). Must
    /// exist in the same config; a missing or non-event collection fails
    /// this collection at load.
    #[serde(default)]
    pub lightning_source: Option<String>,
    /// Per-term overrides for storm-cell significance ranking, keyed by term
    /// name (see `ds_core::cell_facts::DEFAULT_CELL_WEIGHTS`). Omitted terms
    /// keep their default weight; an unknown term name fails this collection
    /// at load rather than silently leaving the default in place.
    ///
    /// A term the cell has no data for drops out of the weighted mean
    /// entirely, so the same table works before and after a new data source
    /// (volume attributes, impact geometry) is wired.
    #[serde(default)]
    pub significance: BTreeMap<String, f64>,
    /// Collection id of a polygon `features` collection naming the areas a
    /// storm can affect (municipalities, catchments, service regions). Joined
    /// onto tracked cells per generation as `over` / `approaching` /
    /// `eta_minutes`, and as the `impact` significance term. Must exist in
    /// the same config and support the Features API; a missing or
    /// non-Features collection fails this collection at load.
    #[serde(default)]
    pub impact_source: Option<String>,
    /// Feature property holding each area's display name (default `"name"`).
    #[serde(default = "default_impact_name_property")]
    pub impact_name_property: String,
    /// Optional numeric feature property (population, households, insured
    /// value) weighting an area's exposure on a log scale. Without it,
    /// exposure is purely geometric — every area counts the same, which is
    /// honest but cannot rank a city above a village.
    #[serde(default)]
    pub impact_weight_property: Option<String>,
    /// Collection id of a polar-volume (`odim-volume`) collection whose radar
    /// sites give each tracked cell its nearest radar, range and lowest-beam
    /// height (#642). Must exist in the same config; a missing or non-volume
    /// collection fails this collection at load.
    #[serde(default)]
    pub radar_source: Option<String>,
}

/// MCP endpoint configuration.
///
/// There is deliberately no default token. `enabled = true` with no
/// resolvable token is a load error rather than an open endpoint — the
/// opposite default would let a typo publish an unauthenticated tool surface
/// that can read every collection.
#[derive(Clone, Deserialize, PartialEq)]
pub struct McpConfig {
    /// Serve `/mcp` at all. Off unless explicitly set.
    #[serde(default)]
    pub enabled: bool,
    /// Environment variable holding the bearer token. Indirection rather than
    /// an inline value, matching `[postgis] dsn_env`: config files get
    /// committed, secrets should not.
    #[serde(default = "default_mcp_token_env")]
    pub token_env: String,
    /// Requests per minute, applied to authenticated requests and to failed
    /// auth attempts as two SEPARATE budgets — so the endpoint total is up to
    /// twice this. Separate on purpose: a shared bucket would let guessing
    /// exhaust the legitimate caller's allowance. 0 lifts the limit on
    /// authenticated requests only: failed attempts then have a fixed 60 a
    /// minute, so uncapping a client never uncaps guessing (#1609).
    #[serde(default = "default_mcp_rate_limit")]
    pub rate_limit_per_min: u64,
    /// Host headers the MCP transport accepts (DNS-rebinding protection).
    ///
    /// Empty (the default) derives the list: loopback names plus the host
    /// from `base_url`. Set this explicitly only when the proxy presents a
    /// Host the server doesn't otherwise know about — several hostnames for
    /// one deployment, say. Getting it wrong is a 403 on every request, so
    /// the derived default is what most deployments should use.
    #[serde(default)]
    pub allowed_hosts: Vec<String>,
}

/// Prints `token_env` only when it names a variable, never a token (#1609).
impl std::fmt::Debug for McpConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Exhaustive, so a new field is shown or redacted on purpose.
        let Self {
            enabled,
            token_env,
            rate_limit_per_min,
            allowed_hosts,
        } = self;
        f.debug_struct("McpConfig")
            .field("enabled", enabled)
            .field("token_env", &shown_env_var(token_env))
            .field("rate_limit_per_min", rate_limit_per_min)
            .field("allowed_hosts", allowed_hosts)
            .finish()
    }
}

fn default_mcp_token_env() -> String {
    "MCP_TOKEN".to_string()
}

fn default_mcp_rate_limit() -> u64 {
    60
}

fn default_impact_name_property() -> String {
    "name".to_string()
}

fn default_nowcast_horizon() -> String {
    "PT2H".to_string()
}

fn default_nowcast_history_frames() -> usize {
    3
}

fn default_nowcast_poll_interval() -> u64 {
    30
}

fn default_nowcast_max_generations() -> usize {
    6
}

fn default_nowcast_max_pixels() -> usize {
    4_000_000
}

fn default_nowcast_min_echo() -> f64 {
    10.0
}

/// Configuration for the station-grid derived collection (#1082): one time
/// slice of a station collection's observations interpolated onto a regular
/// CRS84 analysis grid, served through WMS, Maps, Tiles and EDR. The engine
/// (`engine-station-grid`) checks the values when it is built; a bad value
/// fails the collection, not the whole config.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct StationGridConfig {
    /// Collection id of the station collection to grid (`csv`, `bufr` or a
    /// `postgis` stations shape) in the same config.
    pub source: String,
    /// The source parameters to grid, each a layer of its own: a name, or a
    /// table with that parameter's corrections (#1206).
    pub parameters: Vec<StationGridParameter>,
    /// Collection id of a raster map collection holding terrain height (a
    /// DEM), sampled once onto the analysis grid for lapse-rate correction
    /// (#1206).
    #[serde(default)]
    pub elevation_source: Option<String>,
    /// The `elevation_source` parameter holding the height, when it has
    /// several.
    #[serde(default)]
    pub elevation_parameter: Option<String>,
    /// Collection id of a raster map collection holding a land/sea mask:
    /// cells outside it are nodata (#1206).
    #[serde(default)]
    pub land_mask_source: Option<String>,
    /// The `land_mask_source` parameter holding the mask, when it has
    /// several.
    #[serde(default)]
    pub land_mask_parameter: Option<String>,
    /// Stations of the source's inventory left out of every analysis.
    #[serde(default)]
    pub exclude_where: StationExclusions,
    /// The analysis grid.
    pub grid: StationGridGeometry,
    /// `"idw"` (Shepard inverse-distance weighting, the default), `"adw"`
    /// (angular distance weighting) or `"nearest"`.
    #[serde(default = "default_station_grid_method")]
    pub method: String,
    /// IDW: the power of the inverse distance (default 2). ADW: the exponent
    /// of the exponential distance decay (default 4). Not for `nearest`.
    #[serde(default)]
    pub power: Option<f64>,
    /// ADW only: the correlation decay length in km (default
    /// `search_radius_km`).
    #[serde(default)]
    pub correlation_length_km: Option<f64>,
    /// Stations each cell is interpolated from at most (default 8).
    #[serde(default = "default_station_grid_neighbours")]
    pub max_neighbours: usize,
    /// Stations farther than this from a cell are not used; a cell with
    /// none is nodata (default 150 km).
    #[serde(default = "default_station_grid_radius_km")]
    pub search_radius_km: f64,
    /// A station's value at an analysis time is its latest observation not
    /// after that time and at most this old, ISO 8601 (default `PT1H`).
    #[serde(default = "default_station_grid_max_age")]
    pub max_age: String,
    /// Analysis times every `cadence` (ISO 8601, aligned to 00:00 UTC) over
    /// the source's temporal extent. Unset: the source's own observation
    /// instants (`EdrEngine::observation_instants`), which CSV and BUFR list
    /// and PostGIS does not, so a PostGIS source needs a cadence.
    #[serde(default)]
    pub cadence: Option<String>,
    /// How often the source is checked for new and revised observations.
    #[serde(default = "default_station_grid_poll_interval")]
    pub poll_interval_secs: u64,
    /// The latest analysis times computed ahead of requests, per parameter,
    /// and re-checked for late observations on every poll (default 3).
    #[serde(default = "default_station_grid_precompute")]
    pub precompute: usize,
}

/// The analysis grid of a [`StationGridConfig`].
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct StationGridGeometry {
    /// The grid's CRS: CRS84 (`"EPSG:4326"`, `"CRS:84"` or `"OGC:CRS84"`)
    /// in phase 1.
    #[serde(default = "default_station_grid_crs")]
    pub crs: String,
    /// `[west, south, east, north]` in degrees; `west > east` crosses the
    /// antimeridian.
    pub bbox: [f64; 4],
    /// Cell size in degrees.
    pub resolution: f64,
}

fn default_station_grid_method() -> String {
    "idw".to_string()
}

fn default_station_grid_neighbours() -> usize {
    8
}

fn default_station_grid_radius_km() -> f64 {
    150.0
}

fn default_station_grid_max_age() -> String {
    "PT1H".to_string()
}

fn default_station_grid_poll_interval() -> u64 {
    60
}

fn default_station_grid_precompute() -> usize {
    3
}

fn default_station_grid_crs() -> String {
    "EPSG:4326".to_string()
}

/// License metadata for a collection's data.
///
/// Rendered as an OGC `rel="license"` link in the JSON APIs (href =
/// [`resolved_url`](Self::resolved_url), title = `title`) and a WMS
/// `<Attribution>` element. `title` is required (the human-readable name, e.g.
/// `"CC-BY 4.0"`, or an SPDX id like `"CC-BY-4.0"`); `url` is optional and, when
/// omitted, is synthesized from `title` if it parses as an SPDX identifier.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct LicenseConfig {
    /// Human-readable license name or SPDX identifier (the link title).
    /// Trimmed at load so padding can't leak into the rendered title.
    #[serde(deserialize_with = "de_trimmed_string")]
    pub title: String,
    /// Explicit URL to the license text. When absent, [`resolved_url`] falls
    /// back to an `spdx.org` URL if `title` looks like an SPDX id. Trimmed at
    /// load (like `title`) so the raw field is always clean.
    ///
    /// [`resolved_url`]: Self::resolved_url
    #[serde(default, deserialize_with = "de_trimmed_opt_url")]
    pub url: Option<SourceUrl>,
    /// Media type of the document at `url` (`type` in TOML): the license
    /// link's `type`, which every OGC API link carries (EDR 1.2
    /// `/req/core/rc-collection-info-links` B). Absent, it is `text/html`,
    /// what a license page and the synthesized `spdx.org` URL serve. Only
    /// valid together with `url`.
    #[serde(default, rename = "type", deserialize_with = "de_trimmed_opt_string")]
    pub media_type: Option<String>,
}

impl LicenseConfig {
    /// The license URL to advertise: the explicit `url` if set, else an
    /// `spdx.org` URL synthesized from `title` when it is a plausible SPDX id,
    /// else `None` (the caller emits a license link only when this is `Some`).
    ///
    /// Note: a deprecated `+`-suffix id (e.g. `GPL-2.0+`) is accepted by the
    /// shape check and synthesizes `https://spdx.org/licenses/GPL-2.0+.html`,
    /// which `spdx.org` serves only via a redirect to the canonical
    /// `-or-later` page. For a canonical `href`, set an explicit `url` or use
    /// the non-deprecated id (e.g. `GPL-2.0-or-later`).
    pub fn resolved_url(&self) -> Option<String> {
        if let Some(url) = &self.url {
            // Already trimmed at load by `de_trimmed_opt_string`.
            return Some(url.to_string());
        }
        // SPDX ids are short tokens of [A-Za-z0-9.+-] (e.g. "CC-BY-4.0",
        // "Apache-2.0"). Only synthesize for that shape so a free-text title
        // like "All rights reserved" doesn't produce a bogus link.
        let t = self.title.trim();
        if !t.is_empty()
            && t.len() <= 64
            && t.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '+' | '-'))
        {
            Some(format!("https://spdx.org/licenses/{t}.html"))
        } else {
            None
        }
    }

    /// `(title, href)` for a license **link**, or `None` when no URL is
    /// resolvable (a link object / `<a href>` needs a target). Used for the
    /// JSON `rel="license"` link, which cannot exist without an `href`.
    pub fn card_link(&self) -> Option<(String, String)> {
        self.resolved_url().map(|url| (self.title.clone(), url))
    }

    /// The media type of the [`card_link`](Self::card_link) target: the
    /// configured `type`, else `text/html`.
    pub fn link_type(&self) -> &str {
        self.media_type.as_deref().unwrap_or("text/html")
    }

    /// `(title, href?)` for **display** contexts (HTML cards) that show the
    /// license name even when no URL resolves. Unlike [`card_link`](Self::card_link)
    /// this always yields the title; the href is `None` for a free-text license
    /// with no explicit `url` (rendered as plain text rather than a link).
    pub fn card_label(&self) -> (String, Option<String>) {
        (self.title.clone(), self.resolved_url())
    }
}

/// The provider of a collection's data (#325): a name to credit, and
/// optionally the provider's page.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct AttributionConfig {
    /// The provider's name, trimmed at load.
    #[serde(deserialize_with = "de_trimmed_string")]
    pub title: String,
    /// The provider's page, an http(s) URL, trimmed at load.
    #[serde(default, deserialize_with = "de_trimmed_opt_url")]
    pub url: Option<SourceUrl>,
}

impl AttributionConfig {
    /// `(attribution, attributionMediaType)` as OGC API - Common Part 2
    /// defines the pair, the one encoding of every JSON API: the name linked
    /// to the provider's page as `text/html`, which map clients show as it
    /// is, or the bare name as `text/plain`.
    pub fn markup(&self) -> (String, &'static str) {
        match &self.url {
            Some(url) => (
                format!(
                    "<a href=\"{}\">{}</a>",
                    crate::html::escape(url),
                    crate::html::escape(&self.title)
                ),
                "text/html",
            ),
            None => (self.title.clone(), "text/plain"),
        }
    }
}

/// `type/subtype` of RFC 6838 restricted-name characters, optionally followed
/// by `;` parameters: enough to reject a typo or a bare word.
fn is_media_type(value: &str) -> bool {
    let token = |t: &str| {
        !t.is_empty()
            && t.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"!#$&-^_.+".contains(&b))
    };
    let essence = value.split(';').next().unwrap_or_default().trim();
    essence
        .split_once('/')
        .is_some_and(|(kind, subtype)| token(kind) && token(subtype))
}

/// Preview-SPA tuning knobs. Only affects what `/preview/manifest.json`
/// emits — does NOT constrain the underlying engine.
#[derive(Debug, Clone, Deserialize, Default, PartialEq)]
pub struct PreviewConfig {
    /// ISO 8601 positive duration (e.g. `"PT12H"`, `"P1D"`). When set, the
    /// manifest's `temporal_extent.values` is filtered to entries within
    /// `[max(values) - duration, max(values)]`. Useful for STAC-backed
    /// collections whose archive spans years but whose useful slider range
    /// is the most recent few hours.
    pub time_window: Option<String>,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct WmsConfig {
    /// Named bundle; merges slot-wise with the inline fields (bundles v2),
    /// inline winning each slot it defines.
    pub style_bundle: Option<String>,
    /// Opt out of the built-in per-parameter default styles (#320) for this
    /// collection. Default `true`: parameters of a multi-parameter
    /// collection with no explicit style match the built-in /
    /// `[[parameter_defaults]]` table (temperature → temperature palette,
    /// MSLP → pressure, …) BEFORE falling back to the collection-level
    /// colormap. Set `false` to paint every parameter with the
    /// collection-level style, as before.
    #[serde(default)]
    pub parameter_defaults: Option<bool>,
    /// Built-in colormap name for the default style (e.g., "radar_dbz", "viridis").
    /// Ignored if color_stops are provided. Falls back to "viridis" if not set.
    pub colormap: Option<String>,
    /// Inline color stops for the default style. Overrides the built-in colormap.
    #[serde(default)]
    pub color_stops: Vec<ColorStop>,
    /// Minimum value for the colormap range. Overrides the colormap's built-in range.
    /// Above `max`, here or in any style or parameter range, the palette is
    /// drawn reversed over the range (#872).
    pub min: Option<f64>,
    /// Maximum value for the colormap range. Overrides the colormap's built-in range.
    pub max: Option<f64>,
    /// Named styles in addition to the default. Each style has its own colormap.
    #[serde(default)]
    pub styles: Vec<WmsStyle>,
    /// Per-parameter default colormap overrides. For multi-parameter engines,
    /// each parameter layer can have its own default colormap and range.
    /// Parameters not listed here use the top-level `colormap`/`min`/`max`.
    #[serde(default)]
    pub parameters: Vec<WmsParameterConfig>,
    /// Deprecated: the rendered-image cache size in MB, now
    /// `[server] rendered_cache_mb` (#1028). The cache is one server-wide
    /// cache, not per-collection. Read only while the `[server]` key is
    /// unset, and then the largest value among the WMS, Maps and Tiles
    /// collections wins ([`select_rendered_cache_mb`]).
    #[serde(default)]
    pub rendered_cache_mb: Option<u64>,
    /// Default WebP quality for this collection's WMS, Maps and Tiles
    /// images, 1–100: 1–99 is lossy WebP at that quality, 100 lossless.
    /// Applies when a WebP request names no `QUALITY` / `quality`; an
    /// explicit one wins, including 100 for lossless. Unset = lossless.
    /// Continuous-tone layers such as satellite IR are several times smaller
    /// and faster to encode lossy; keep colormapped radar classes lossless.
    /// Collection-level only: not part of style bundles, which carry styles.
    #[serde(default)]
    pub webp_quality: Option<u8>,
    /// Keys `[wms]` does not know, warned about at load
    /// ([`ServerConfig::style_key_warnings`]).
    #[serde(flatten)]
    pub unknown_keys: BTreeMap<String, serde::de::IgnoredAny>,
}

/// Per-parameter default colormap configuration for WMS.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct WmsParameterConfig {
    /// Parameter short name (e.g., "2t", "msl"). Matched exactly (case-sensitive) against the engine's parameter short names.
    pub name: String,
    /// Built-in colormap name for this parameter's default style.
    pub colormap: Option<String>,
    /// Custom color stops (overrides colormap).
    #[serde(default)]
    pub color_stops: Vec<ColorStop>,
    /// Minimum value for this parameter's colormap range.
    pub min: Option<f64>,
    /// Maximum value for this parameter's colormap range.
    pub max: Option<f64>,
    /// Keys this entry does not know, warned about at load
    /// ([`ServerConfig::style_key_warnings`]).
    #[serde(flatten)]
    pub unknown_keys: BTreeMap<String, serde::de::IgnoredAny>,
}

/// A named WMS style with its own colormap configuration.
///
/// Unknown keys load but are kept in `unknown_keys` and warned about at load
/// ([`ServerConfig::style_key_warnings`]), so a key meant for the `contour`
/// table (`interval = 4` directly in the style) is reported, while a stray
/// key in a deployed config cannot stop the server at its next restart.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct WmsStyle {
    /// Style name. Optional when `colormap` is set — defaults to the
    /// colormap name.
    #[serde(default)]
    pub name: Option<String>,
    /// Style title. Defaults to the referenced palette's title, then to
    /// the style name.
    pub title: Option<String>,
    /// Built-in colormap name.
    pub colormap: Option<String>,
    /// Custom color stops (overrides colormap).
    #[serde(default)]
    pub color_stops: Vec<ColorStop>,
    /// Minimum value for the colormap range.
    pub min: Option<f64>,
    /// Maximum value for the colormap range.
    pub max: Option<f64>,
    /// Data parameter to render for this style. For multi-parameter engines
    /// (e.g., querydata), selects which parameter's data is returned.
    /// If not set, the engine's default parameter is used.
    pub parameter: Option<String>,
    /// Parameter layers this style is offered on, for one style shared by
    /// several parameters (e.g. a temperature palette on `t`, `2t` and
    /// `TMP`). Each listed layer renders its own parameter. The style is not
    /// offered on the collection's base layer, which has no single parameter
    /// to draw. Mutually exclusive with `parameter`.
    #[serde(default)]
    pub parameters: Vec<String>,
    /// Draw contour lines (#1378): isobars, isotherms, height contours.
    /// With `colormap` or `color_stops` the lines are drawn over that fill;
    /// without, the style is the lines alone and needs a `name`.
    #[serde(default)]
    pub contour: Option<ContourConfig>,
    /// Keys this style does not know, warned about at load.
    #[serde(flatten)]
    pub unknown_keys: BTreeMap<String, serde::de::IgnoredAny>,
}

/// Default contour line colour: opaque black.
pub const DEFAULT_CONTOUR_COLOR: &str = "#000000";
/// Default contour line width, in output pixels.
pub const DEFAULT_CONTOUR_WIDTH: f64 = 1.0;
/// The widest contour line, in output pixels. A render reads
/// `ceil(width / 2 + 0.5)` pixels past its edges, so the cap bounds that
/// margin.
pub const MAX_CONTOUR_WIDTH: f64 = 8.0;

/// A style's `contour` table (#1378): lines at every value `base + k ×
/// interval`, in the parameter's served unit. Unknown keys are a load
/// error.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ContourConfig {
    /// Spacing between lines, in the parameter's unit (`4` for hPa, `400`
    /// for Pa). Positive and finite.
    pub interval: f64,
    /// A value a line passes through (default 0): `273.15` puts the 0 °C
    /// isotherm on a kelvin field.
    #[serde(default)]
    pub base: f64,
    /// Line colour, `#RRGGBB` or `#RRGGBBAA` (default black).
    #[serde(default)]
    pub color: Option<String>,
    /// Line width in output pixels, anti-aliased (default 1, at most
    /// [`MAX_CONTOUR_WIDTH`]).
    #[serde(default)]
    pub width: Option<f64>,
}

impl ContourConfig {
    /// Check the values, naming `owner` in the error.
    pub fn validate(&self, owner: &str) -> Result<(), crate::error::DataServerError> {
        validate_contour(
            owner,
            self.interval,
            self.base,
            self.color.as_deref(),
            self.width,
        )
    }
}

/// The checks every contour definition shares: a style's `contour` table
/// and a `[[parameter_defaults.contours]]` entry.
fn validate_contour(
    owner: &str,
    interval: f64,
    base: f64,
    color: Option<&str>,
    width: Option<f64>,
) -> Result<(), crate::error::DataServerError> {
    use crate::error::DataServerError::Config;
    if !(interval.is_finite() && interval > 0.0) {
        return Err(Config(format!(
            "{owner}: contour interval must be a positive number, got {interval}"
        )));
    }
    if !base.is_finite() {
        return Err(Config(format!(
            "{owner}: contour base must be a finite number, got {base}"
        )));
    }
    if let Some(color) = color {
        validate_hex_color(color).map_err(|e| Config(format!("{owner}: contour color: {e}")))?;
    }
    if let Some(width) = width {
        if !(width.is_finite() && width > 0.0 && width <= MAX_CONTOUR_WIDTH) {
            return Err(Config(format!(
                "{owner}: contour width must be more than 0 and at most \
                 {MAX_CONTOUR_WIDTH} pixels, got {width}"
            )));
        }
    }
    Ok(())
}

/// Validate a style's `contour` table against the style's own fields: a
/// lines-only style (no `colormap`, no `color_stops`) has no fill whose
/// range `min`/`max` could set.
fn validate_style_contour(
    owner: &str,
    name: &str,
    contour: Option<&ContourConfig>,
    has_fill: bool,
    has_range: bool,
) -> Result<(), crate::error::DataServerError> {
    let Some(contour) = contour else {
        return Ok(());
    };
    let owner = format!("{owner} style '{name}'");
    contour.validate(&owner)?;
    if !has_fill && has_range {
        return Err(crate::error::DataServerError::Config(format!(
            "{owner}: min/max set the range of a fill under the contour lines; \
             give the style a colormap or color_stops, or remove them"
        )));
    }
    Ok(())
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct ColorStop {
    pub value: f64,
    /// Color in "#RRGGBB" or "#RRGGBBAA" hex format.
    pub color: String,
}

/// Default size of the shared rendered-image cache, in MB, when neither
/// `[server] rendered_cache_mb` nor a collection's deprecated
/// `[wms] rendered_cache_mb` sets it (#1010, #1028).
///
/// Sized on a day of WMS GetMaps from a live deployment (85 000 requests,
/// all viewports; 4 % repeated an earlier request exactly). Replaying those
/// repeats through the cache served 1 900 of them at 128 MB, 2 300 at
/// 256 MB and 2 200 at 512 MB. 256 MB holds roughly the last 25 minutes of
/// renders, and about 1 hit in 8 reuses an older image, so the step down
/// from 512 MB costs at most that share. The meta-tile cache (`[server]
/// metatile_cache_mb`) is the one whose hit rate grows with memory.
pub const DEFAULT_RENDERED_CACHE_MB: u64 = 256;

/// The rendered-image cache size in MB, and the WARN lines for the caller to
/// log about how it was chosen (#1028).
///
/// `server` (`[server] rendered_cache_mb`) is the size when set. Otherwise
/// the deprecated `[wms] rendered_cache_mb` of the collections that serve
/// WMS, Maps or Tiles sizes it: the largest value, so neither the order of
/// the collections nor which of them loaded can change it. With neither,
/// [`DEFAULT_RENDERED_CACHE_MB`].
///
/// Warnings: with `server` set, one saying any collection keys are ignored.
/// Otherwise a deprecation notice whenever a collection sets the key, and a
/// second when the collections disagree, naming the size chosen.
pub fn select_rendered_cache_mb(
    server: Option<u64>,
    collections: &[CollectionConfig],
) -> (u64, Vec<String>) {
    let mut keyed: Vec<(&str, u64)> = rendered_cache_keyed(collections).collect();
    keyed.sort_unstable();
    let ids: Vec<&str> = keyed.iter().map(|&(id, _)| id).collect();
    let mut sizes: Vec<u64> = keyed.iter().map(|&(_, mb)| mb).collect();
    sizes.sort_unstable();
    sizes.dedup();

    if let Some(mb) = server {
        let warnings = if ids.is_empty() {
            Vec::new()
        } else {
            vec![format!(
                "[server] rendered_cache_mb = {mb} sizes the rendered-image cache; the \
                 deprecated [wms] rendered_cache_mb of {} is ignored, remove it",
                quoted_collection_ids(&ids)
            )]
        };
        return (mb, warnings);
    }
    let Some(&largest) = sizes.last() else {
        return (DEFAULT_RENDERED_CACHE_MB, Vec::new());
    };
    let mut warnings = vec![format!(
        "[wms] rendered_cache_mb is deprecated, set by {}: the rendered-image cache is one \
         server-wide cache, size it with [server] rendered_cache_mb instead",
        quoted_collection_ids(&ids)
    )];
    if sizes.len() > 1 {
        let listed: Vec<String> = sizes.iter().map(u64::to_string).collect();
        warnings.push(format!(
            "[wms] rendered_cache_mb differs between collections: {} MB; using the largest, \
             {largest} MB",
            listed.join(", ")
        ));
    }
    (largest, warnings)
}

/// The deprecated `[wms] rendered_cache_mb` of the collections that serve
/// WMS, Maps or Tiles, by collection id.
fn rendered_cache_keyed(
    collections: &[CollectionConfig],
) -> impl Iterator<Item = (&str, u64)> + '_ {
    collections
        .iter()
        .filter(|c| {
            c.apis
                .iter()
                .any(|api| matches!(api.as_str(), "wms" | "maps" | "tiles"))
        })
        .filter_map(|c| Some((c.id.as_str(), c.wms.as_ref()?.rendered_cache_mb?)))
}

/// `collection 'a'`, `collections 'a', 'b'`, or the first few ids of a long
/// list and how many more, for a WARN line.
fn quoted_collection_ids(ids: &[&str]) -> String {
    const SHOWN: usize = 5;
    let noun = if ids.len() == 1 {
        "collection"
    } else {
        "collections"
    };
    let shown: Vec<String> = ids.iter().take(SHOWN).map(|id| format!("'{id}'")).collect();
    let more = ids.len().saturating_sub(SHOWN);
    if more == 0 {
        format!("{noun} {}", shown.join(", "))
    } else {
        format!("{noun} {} and {more} more", shown.join(", "))
    }
}

impl CollectionConfig {
    /// The settings of this collection that name a remote server it reads
    /// or lets data be read from, as `(key, URL)`. A `data_path` may be a
    /// local path. An engine's new one belongs here. Azure's `token_url` and
    /// `endpoint` do not: they take plain http to a loopback host only
    /// ([`AzureSourceConfig::check`]).
    fn remote_sources(&self) -> Vec<(&'static str, &SourceUrl)> {
        type Source<'a> = (&'static str, &'a SourceUrl);
        fn one<'a>(key: &'static str, url: &'a Option<SourceUrl>) -> Option<Source<'a>> {
            url.as_ref().map(|url| (key, url))
        }
        let mut sources = Vec::from_iter(one("'data_path'", &self.data_path));
        if let Some(cap) = &self.cap {
            sources.extend(one("cap 'data_path'", &cap.data_path));
            sources.extend(one("cap 'feed_url'", &cap.feed_url));
            let allowed = cap.feed_allowlist.iter();
            sources.extend(allowed.map(|url| ("cap 'feed_allowlist' entry", url)));
            let wis2 = cap.wis2.iter();
            sources.extend(wis2.map(|wis2| ("cap.wis2 'broker'", &wis2.broker)));
        }
        if let Some(bufr) = &self.bufr {
            sources.extend(one("bufr 'data_path'", &bufr.data_path));
            let wis2 = bufr.wis2.iter();
            sources.extend(wis2.map(|wis2| ("bufr.wis2 'broker'", &wis2.broker)));
        }
        if let Some(geotiff) = &self.geotiff {
            sources.extend(one("geotiff 'endpoint'", &geotiff.endpoint));
            sources.extend(one("geotiff 'stac_url'", &geotiff.stac_url));
            let allowed = geotiff.stac_asset_allowlist.iter().flatten();
            sources.extend(allowed.map(|url| ("geotiff 'stac_asset_allowlist' entry", url)));
        }
        if let Some(grib) = &self.grib {
            sources.extend(one("grib 'data_path'", &grib.data_path));
            sources.extend(one("grib 'endpoint'", &grib.endpoint));
            let wis2 = grib.wis2.iter();
            sources.extend(wis2.map(|wis2| ("grib.wis2 'broker'", &wis2.broker)));
            if let Some(fallback) = &grib.fallback {
                sources.extend(one("grib.fallback 'endpoint'", &fallback.endpoint));
            }
        }
        if let Some(netcdf) = &self.netcdf {
            sources.extend(one("netcdf 'data_path'", &netcdf.data_path));
            sources.extend(one("netcdf 'catalog_url'", &netcdf.catalog_url));
        }
        if let Some(odim) = &self.odim {
            sources.extend(one("odim 'endpoint'", &odim.endpoint));
        }
        if let Some(satellite) = &self.satellite {
            sources.extend(one("satellite 'data_path'", &satellite.data_path));
            sources.extend(one("satellite 'endpoint'", &satellite.endpoint));
        }
        if let Some(zarr) = &self.zarr {
            sources.extend(one("zarr 'data_path'", &zarr.data_path));
            sources.extend(one("zarr 'endpoint'", &zarr.endpoint));
        }
        sources
    }
}

impl ServerConfig {
    /// One WARN line for the caller to log per remote source setting of a
    /// collection that names a plain `http://` or `mqtt://` server (#1613),
    /// unless its `allow_insecure_http` accepts them: the collection, the
    /// key and the URL without its credentials. What it sends could be read
    /// or replaced on the way. A loopback host is exempt, and nothing else
    /// is: a private network is still a network. They load anyway, as a
    /// deployed config must not stop the server at its next restart without
    /// notice; the WARN, naming a future release, is the notice.
    pub fn plain_http_warnings(&self) -> Vec<String> {
        let mut warnings = Vec::new();
        for collection in &self.collections {
            if collection.allow_insecure_http {
                continue;
            }
            for (key, url) in collection.remote_sources() {
                // A URL's scheme is case-insensitive.
                let Some((scheme, rest)) = url.split_once("://") else {
                    continue;
                };
                let scheme = scheme.to_ascii_lowercase();
                let secure = match scheme.as_str() {
                    "http" => "https",
                    "mqtt" => "mqtts",
                    _ => continue,
                };
                if is_loopback(url_host(rest)) {
                    continue;
                }
                warnings.push(format!(
                    "Collection '{}': {key} '{}' is plain {scheme}, so its data is neither \
                     encrypted nor authenticated on the way; use {secure} where the server \
                     offers it, or set `allow_insecure_http = true` on the collection to \
                     accept it. Without either, a future release will refuse \
                     to load this config",
                    collection.id,
                    crate::redact::url(url)
                ));
            }
        }
        warnings
    }

    /// One WARN line for the caller to log per style block with keys it
    /// does not know: a collection's `[wms]`, `[[wms.styles]]` and
    /// `[[wms.parameters]]` entries, and a style bundle's default, extras
    /// and parameter entries, naming the collection or bundle, the block
    /// and the keys. They load anyway: one invalid collection file rejects
    /// the whole config, so a stray key in a deployed config must not stop
    /// the server at its next restart. A `contour` table (#1378) outside a
    /// style entry or extra, where it draws nothing, says where it belongs.
    /// The `contour` table itself rejects unknown keys. A named style that
    /// gives nothing to draw with, no `colormap`, `color_stops` or
    /// `contour`, is warned about too: it draws the generic viridis (#97).
    pub fn style_key_warnings(&self) -> Vec<String> {
        type Unknown = BTreeMap<String, serde::de::IgnoredAny>;
        // `owner: unknown key(s) 'a', 'b' ignored`, and where a `contour`
        // table sits outside a style, where it draws nothing, where it
        // belongs.
        fn warning(owner: String, unknown: &Unknown, styled: bool) -> Option<String> {
            if unknown.is_empty() {
                return None;
            }
            let keys: Vec<String> = unknown.keys().map(|k| format!("'{k}'")).collect();
            let hint = if !styled && unknown.contains_key("contour") {
                " (a contour table draws lines only in a [[wms.styles]] entry or a \
                 [[style_bundles.extras]] entry)"
            } else {
                ""
            };
            Some(format!(
                "{owner}: unknown key(s) {} ignored{hint}",
                keys.join(", ")
            ))
        }
        // `owner` is a named style without anything to draw with (#97).
        fn unpainted(
            owner: &str,
            colormap: &Option<String>,
            stops: &[ColorStop],
            contour: &Option<ContourConfig>,
        ) -> Option<String> {
            (colormap.is_none() && stops.is_empty() && contour.is_none()).then(|| {
                format!(
                    "{owner}: no colormap, color_stops or contour, so it draws the generic \
                     viridis palette; set one of them"
                )
            })
        }
        let mut warnings = Vec::new();
        for bundle in &self.style_bundles {
            let id = &bundle.id;
            warnings.extend(warning(
                format!("Style bundle '{id}' default"),
                &bundle.default.unknown_keys,
                false,
            ));
            for extra in &bundle.extras {
                let name = extra.effective_name().unwrap_or("<unnamed>");
                let owner = format!("Style bundle '{id}' extra '{name}'");
                warnings.extend(unpainted(
                    &owner,
                    &extra.colormap,
                    &extra.color_stops,
                    &extra.contour,
                ));
                warnings.extend(warning(owner, &extra.unknown_keys, true));
            }
            for parameter in &bundle.parameters {
                warnings.extend(warning(
                    format!("Style bundle '{id}' parameters entry '{}'", parameter.name),
                    &parameter.unknown_keys,
                    false,
                ));
            }
        }
        for collection in &self.collections {
            let Some(wms) = &collection.wms else {
                continue;
            };
            let id = &collection.id;
            warnings.extend(warning(
                format!("Collection '{id}' [wms]"),
                &wms.unknown_keys,
                false,
            ));
            for style in &wms.styles {
                let name = style.effective_name().unwrap_or("<unnamed>");
                let owner = format!("Collection '{id}' [[wms.styles]] '{name}'");
                warnings.extend(unpainted(
                    &owner,
                    &style.colormap,
                    &style.color_stops,
                    &style.contour,
                ));
                warnings.extend(warning(owner, &style.unknown_keys, true));
            }
            for parameter in &wms.parameters {
                warnings.extend(warning(
                    format!("Collection '{id}' [[wms.parameters]] '{}'", parameter.name),
                    &parameter.unknown_keys,
                    false,
                ));
            }
        }
        warnings
    }

    /// The collections whose deprecated `[wms] rendered_cache_mb`
    /// [`select_rendered_cache_mb`] reads: those that serve WMS, Maps or
    /// Tiles, by id, with the value.
    pub fn deprecated_rendered_cache_mb(&self) -> impl Iterator<Item = (&str, u64)> + '_ {
        rendered_cache_keyed(&self.collections)
    }

    /// [`select_rendered_cache_mb`] over this config: `[server]
    /// rendered_cache_mb` and the collections.
    pub fn rendered_cache_mb(&self) -> (u64, Vec<String>) {
        select_rendered_cache_mb(self.server.rendered_cache_mb, &self.collections)
    }

    /// The key [`Self::rendered_cache_mb`] took the size from:
    /// `[server] rendered_cache_mb`, the deprecated `[wms]
    /// rendered_cache_mb` of a collection, or `None` for the default (#1306).
    pub fn rendered_cache_key(&self) -> Option<&'static str> {
        if self.server.rendered_cache_mb.is_some() {
            Some("[server] rendered_cache_mb")
        } else if rendered_cache_keyed(&self.collections).next().is_some() {
            Some("[wms] rendered_cache_mb")
        } else {
            None
        }
    }
}

/// Default `[server] metatile_cache_mb`.
pub const DEFAULT_METATILE_CACHE_MB: u64 = 1024;

fn default_watch_debounce_ms() -> u64 {
    500
}

fn default_startup_concurrency() -> usize {
    4
}

fn default_startup_readiness_grace_secs() -> u64 {
    300
}

/// Shared WMS style set: one default + zero or more named extras.
#[derive(Debug, Clone, Deserialize)]
pub struct StyleBundle {
    /// Unique identifier referenced from `WmsConfig::style_bundle`.
    pub id: String,
    /// The default style (served when no STYLES= is given, or STYLES=default).
    pub default: StyleBundleDefault,
    /// Named extras — each becomes an additional WMS style for every
    /// collection that references this bundle.
    #[serde(default)]
    pub extras: Vec<StyleBundleExtra>,
    /// Per-parameter default styles shared by every collection bound to
    /// this bundle (bundles v2) — same shape as `[[wms.parameters]]`. An
    /// inline `[[wms.parameters]]` entry with the same name wins slot-wise.
    /// This is what lets N radar-volume collections share one ~500-line
    /// per-moment style block instead of copy-pasting it.
    #[serde(default)]
    pub parameters: Vec<WmsParameterConfig>,
}

/// Default style inside a `StyleBundle`.
#[derive(Debug, Clone, Deserialize)]
pub struct StyleBundleDefault {
    pub colormap: Option<String>,
    #[serde(default)]
    pub color_stops: Vec<ColorStop>,
    pub min: Option<f64>,
    pub max: Option<f64>,
    /// Keys the default does not know, warned about at load
    /// ([`ServerConfig::style_key_warnings`]).
    #[serde(flatten)]
    pub unknown_keys: BTreeMap<String, serde::de::IgnoredAny>,
}

/// Named extra style inside a `StyleBundle`. Unknown keys are warned about
/// at load, as in [`WmsStyle`].
#[derive(Debug, Clone, Deserialize)]
pub struct StyleBundleExtra {
    /// Style name. Optional when `colormap` is set — it then defaults to
    /// the colormap name, so a pure palette reference is one line.
    #[serde(default)]
    pub name: Option<String>,
    /// Style title. Defaults to the referenced palette's title, then to
    /// the style name.
    pub title: Option<String>,
    pub colormap: Option<String>,
    #[serde(default)]
    pub color_stops: Vec<ColorStop>,
    pub min: Option<f64>,
    pub max: Option<f64>,
    pub parameter: Option<String>,
    /// Parameter layers this extra is offered on; see
    /// [`WmsStyle::parameters`]. Mutually exclusive with `parameter`.
    #[serde(default)]
    pub parameters: Vec<String>,
    /// Contour lines; see [`WmsStyle::contour`].
    #[serde(default)]
    pub contour: Option<ContourConfig>,
    /// Keys this extra does not know, warned about at load.
    #[serde(flatten)]
    pub unknown_keys: BTreeMap<String, serde::de::IgnoredAny>,
}

/// A named, reusable colormap (`[[colormaps]]` in the top-level config, or
/// one `.toml` file in `colormaps_dir`). Registered next to the built-in
/// palettes; the name is then valid anywhere a built-in name is accepted.
/// A user colormap may shadow a built-in name (replacing it deployment-wide,
/// logged as a warning); duplicate user names are a config error.
#[derive(Debug, Clone, Deserialize)]
pub struct ColormapDef {
    /// Registry name referenced by `colormap = "<name>"`. In a
    /// `colormaps_dir` file this may be omitted — it defaults to the file
    /// stem (a mismatch logs a warning, mirroring per-collection files).
    #[serde(default)]
    pub name: Option<String>,
    /// Human-readable title (legends/UI).
    pub title: Option<String>,
    /// `"linear"` (default) — gradient between stops — or `"step"` —
    /// discrete classes, each value taking the highest stop at or below it.
    #[serde(default)]
    pub interpolation: Option<String>,
    /// The palette stops (`#RRGGBB` / `#RRGGBBAA`), at least one required.
    #[serde(default)]
    pub color_stops: Vec<ColorStop>,
    /// Optional color for nodata pixels (default fully transparent).
    pub nodata_color: Option<String>,
}

impl ColormapDef {
    /// Validate one definition. `owner` names the source (config.toml index
    /// or a colormaps_dir filename) in error messages; `name` is the
    /// resolved registry name.
    pub fn validate(&self, owner: &str, name: &str) -> Result<(), crate::error::DataServerError> {
        if name.is_empty() {
            return Err(crate::error::DataServerError::Config(format!(
                "{owner}: colormap has an empty name"
            )));
        }
        match self.interpolation.as_deref() {
            None | Some("linear") | Some("step") => {}
            Some(other) => {
                return Err(crate::error::DataServerError::Config(format!(
                    "{owner}: colormap '{name}': interpolation must be \
                     \"linear\" or \"step\", got \"{other}\""
                )));
            }
        }
        if self.color_stops.is_empty() {
            return Err(crate::error::DataServerError::Config(format!(
                "{owner}: colormap '{name}' has no color_stops"
            )));
        }
        for stop in &self.color_stops {
            if !stop.value.is_finite() {
                return Err(crate::error::DataServerError::Config(format!(
                    "{owner}: colormap '{name}': non-finite stop value"
                )));
            }
            validate_hex_color(&stop.color).map_err(|e| {
                crate::error::DataServerError::Config(format!("{owner}: colormap '{name}': {e}"))
            })?;
        }
        if let Some(nd) = &self.nodata_color {
            validate_hex_color(nd).map_err(|e| {
                crate::error::DataServerError::Config(format!(
                    "{owner}: colormap '{name}': nodata_color: {e}"
                ))
            })?;
        }
        Ok(())
    }
}

/// Minimal `#RRGGBB` / `#RRGGBBAA` shape check. The authoritative parser
/// lives in ds-render (which depends on this crate, so it can't be called
/// from here); this catches typos at config load with a clear message.
fn validate_hex_color(s: &str) -> Result<(), String> {
    let digits = s.strip_prefix('#').unwrap_or(s);
    if (digits.len() == 6 || digits.len() == 8) && digits.chars().all(|c| c.is_ascii_hexdigit()) {
        Ok(())
    } else {
        Err(format!(
            "invalid hex color '{s}' (expected #RRGGBB or #RRGGBBAA)"
        ))
    }
}

impl StyleBundleExtra {
    /// The style's registry name: explicit `name`, else the colormap name.
    pub fn effective_name(&self) -> Option<&str> {
        self.name.as_deref().or(self.colormap.as_deref())
    }
}

impl WmsStyle {
    /// The style's registry name: explicit `name`, else the colormap name.
    pub fn effective_name(&self) -> Option<&str> {
        self.name.as_deref().or(self.colormap.as_deref())
    }
}

/// Validate a named style's layer scope: `parameter` and `parameters` are
/// mutually exclusive, and a `parameters` list names each layer once.
fn validate_style_scope(
    owner: &str,
    name: &str,
    parameter: Option<&str>,
    parameters: &[String],
) -> Result<(), crate::error::DataServerError> {
    use crate::error::DataServerError::Config;
    if parameters.is_empty() {
        return Ok(());
    }
    if parameter.is_some() {
        return Err(Config(format!(
            "{owner}: style '{name}' sets both 'parameter' and 'parameters'; \
             use 'parameters' alone to offer it on several parameter layers"
        )));
    }
    let mut seen = std::collections::HashSet::new();
    for p in parameters {
        if p.trim().is_empty() {
            return Err(Config(format!(
                "{owner}: style '{name}' has an empty entry in 'parameters'"
            )));
        }
        if !seen.insert(p.as_str()) {
            return Err(Config(format!(
                "{owner}: style '{name}' lists parameter '{p}' twice in 'parameters'"
            )));
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct GeoTiffConfig {
    /// Simple filename template with strftime placeholders.
    /// E.g. `"OPERA@%Y%m%dT%H%M@0@ACRR.tiff"` or `"radar_%Y%m%dT%H%MZ.tif"`
    /// Auto-derives regex and timestamp format. Preferred over filename_pattern.
    /// The whole filename must match, so partial uploads never do.
    pub filename_template: Option<String>,
    /// Regex pattern with a named capture group `timestamp` for extracting
    /// timestamps from filenames. E.g. `^radar_(?P<timestamp>\d{8}T\d{4}Z)\.tif$`
    /// Only needed for complex patterns that filename_template can't express.
    /// Used as written: without `^…$` anchors partial uploads may match.
    pub filename_pattern: Option<String>,
    /// chrono strftime format for parsing the captured timestamp string.
    /// E.g. `%Y%m%dT%H%MZ`. Only needed when using filename_pattern.
    pub timestamp_format: Option<String>,
    /// The parameter name this collection represents. E.g. "reflectivity"
    pub parameter: String,
    /// Unit of measurement. E.g. "dBZ"
    pub unit: String,
    /// Directory poll interval in seconds. Default: 30
    #[serde(default = "default_poll_interval")]
    pub poll_interval_secs: u64,
    /// Glob patterns for files to exclude (e.g. temporary files).
    /// Default: ["*.tmp", "*.part"] ([`crate::temp_files::PARTIAL_SUFFIXES`]).
    /// Hidden (`.name`) files are skipped whatever this holds (#1009).
    #[serde(default = "default_exclude_patterns")]
    pub exclude_patterns: Vec<String>,
    /// Maximum number of files to keep in the catalog (most recent by timestamp).
    /// Default: None (no limit). Useful for S3 sources to avoid downloading
    /// hundreds of files. E.g. `max_files = 24` keeps the latest 2 hours of
    /// 5-minute radar data.
    pub max_files: Option<usize>,
    /// Tile cache size in megabytes for remote COG byte-range reads.
    /// Caches compressed tile bytes to avoid repeated S3/HTTP fetches.
    /// Unset: [`DEFAULT_TILE_CACHE_MB`], which `[memory] mode = "auto"`
    /// may resize. Set to 0 to disable; `{ min, max }` leaves it to the
    /// memory plan within those bounds (#1313). The size is
    /// [`Self::effective_tile_cache_mb`].
    #[serde(default)]
    pub tile_cache_mb: Option<CacheSize>,

    /// Band number to read (1-based). Default: 1.
    /// For multi-band files, selects which band contains the parameter values.
    /// E.g. OPERA radar files have band 1 = data, band 2 = quality.
    #[serde(default = "default_band")]
    pub band: u32,

    /// Override nodata value. Takes precedence over the file's GDAL_NODATA tag.
    /// Use when files lack a nodata tag (e.g., SMHI radar uses 255 but doesn't declare it).
    pub nodata: Option<f64>,
    /// Raw value the source writes where it measured and found nothing, such
    /// as a radar composite's "no echo" (ODIM's `undetect`). GeoTIFF has no
    /// tag for it, so it is stated here. EDR answers null for it, as the ODIM
    /// engine does (#1437); maps draw it as the value it scales to. Unset,
    /// it is a value like any other.
    pub undetect: Option<f64>,
    /// Override scale factor. Takes precedence over the file's GDAL_METADATA SCALE.
    /// Physical value = raw * scale + offset.
    pub scale: Option<f64>,
    /// Override offset. Takes precedence over the file's GDAL_METADATA OFFSET.
    pub offset: Option<f64>,

    /// STAC API items endpoint URL. Mutually exclusive with `data_path` and
    /// `endpoint+bucket`. E.g. `"https://api.example.com/collections/radar/items"`
    pub stac_url: Option<SourceUrl>,
    /// Asset key to extract from STAC items. Default: "data".
    #[serde(default = "default_stac_asset_key")]
    pub stac_asset_key: String,
    /// Required SSRF protection: list of allowed URL prefixes for asset URLs.
    /// E.g. `["https://thredds.met.no/"]`. Required when `stac_url` is set.
    pub stac_asset_allowlist: Option<Vec<SourceUrl>>,

    /// S3-compatible endpoint URL. When set with `bucket`, replaces `data_path`
    /// for remote access. E.g. `"https://s3.waw3-1.cloudferro.com"`
    pub endpoint: Option<SourceUrl>,
    /// S3 bucket name. Required when `endpoint` is set.
    pub bucket: Option<String>,
    /// Object prefix pattern, optionally with strftime date templates.
    /// E.g. `"%Y/%m/%d/OPERA/COMP/"` expands to `"2026/03/25/OPERA/COMP/"`.
    /// Re-evaluated on each poll cycle so it stays current across date boundaries.
    pub prefix_pattern: Option<String>,
    /// ISO 8601 duration defining the time window for file selection.
    /// Negative = past (observations), positive = future (forecasts).
    /// E.g. `-PT2H` keeps files from the past 2 hours, `PT6H` keeps the next 6 hours.
    /// Also determines how many date-prefixes to scan automatically.
    /// When not set, all files are kept (subject to max_files).
    pub time_window: Option<String>,
    /// Number of days to scan when prefix_pattern contains date templates.
    /// Default: auto-derived from time_window. Override if needed.
    pub scan_days: Option<u32>,
}

fn default_stac_asset_key() -> String {
    "data".to_string()
}

/// Default `[geotiff] tile_cache_mb`.
pub const DEFAULT_TILE_CACHE_MB: u64 = 256;

impl GeoTiffConfig {
    /// The tile cache size in MiB `tile_cache_mb` gives a remote source:
    /// [`DEFAULT_TILE_CACHE_MB`] when unset, a range's clamped into it.
    pub fn effective_tile_cache_mb(&self) -> u64 {
        resolve_cache_size(self.tile_cache_mb, DEFAULT_TILE_CACHE_MB)
    }
}

fn default_band() -> u32 {
    1
}

fn default_poll_interval() -> u64 {
    30
}

fn default_querydata_max_runs() -> usize {
    4
}

fn default_exclude_patterns() -> Vec<String> {
    crate::temp_files::partial_exclude_patterns()
}

fn default_engine_type() -> String {
    "csv".to_string()
}

fn default_apis() -> Vec<String> {
    vec!["edr".to_string()]
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct QueryDataConfig {
    /// Parameter to expose for WMS/Maps rendering. Must match a parameter name
    /// in the querydata file. If not set, the first parameter is used.
    pub wms_parameter: Option<String>,
    /// Directory poll interval in seconds. Default: 30.
    #[serde(default = "default_poll_interval")]
    pub poll_interval_secs: u64,
    /// How many recent model runs (`.sqd` files, keyed by origin/analysis time)
    /// to retain and expose as OGC EDR instances / a WMS `reference_time`
    /// dimension. The newest run is always the default for un-pinned queries.
    /// Default: 4. Set to 1 to keep only the latest run (no model-run history).
    #[serde(default = "default_querydata_max_runs")]
    pub max_runs: usize,
    /// The vertical level to serve, by the value the file gives it: `850`
    /// for 850 hPa in a pressure-level file (#41). Every map and EDR query
    /// reads this one level. Unset: the file's first level. A file without
    /// the level does not load, its error naming the levels it has.
    #[serde(default)]
    pub level: Option<f64>,
}

impl QueryDataConfig {
    /// Defaults for an auto-discovered local `.sqd` directory (#411): no WMS
    /// parameter selected (the first is used for rendering), default poll/runs.
    pub fn auto_default() -> Self {
        QueryDataConfig {
            wms_parameter: None,
            poll_interval_secs: default_poll_interval(),
            max_runs: default_querydata_max_runs(),
            level: None,
        }
    }
}

fn default_cap_poll_interval() -> u64 {
    300
}

fn default_circle_segments() -> u32 {
    64
}

fn default_geocode_property() -> String {
    "code".to_string()
}

fn default_status_filter() -> Vec<String> {
    vec!["Actual".to_string()]
}

fn default_bufr_poll_interval() -> u64 {
    60
}

fn default_bufr_retention() -> String {
    "PT24H".to_string()
}

fn default_bufr_max_stations() -> usize {
    50_000
}

fn default_bufr_stale_after() -> String {
    "PT2H".to_string()
}

fn default_bufr_position_radius_km() -> f64 {
    25.0
}

/// Configuration for the BUFR surface-observation engine
/// (`engine_type = "bufr"`, APIs `edr` + `features`).
///
/// Decodes WMO BUFR station reports (SYNOP / SHIP templates) into an
/// in-memory, time-windowed store: one location per station, one row per
/// report time, one column per configured parameter. The source is
/// **exactly one** of a polled directory / object-store prefix of BUFR files
/// (`data_path`) or a WIS2 Global Broker subscription (`[bufr.wis2]`). See
/// `crates/engine-bufr/CLAUDE.md`.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct BufrConfig {
    /// Directory or object-store prefix of BUFR files (`*.bufr`, `*.bufr4`,
    /// `*.bin`, `*.b`), re-listed every `poll_interval_secs`; only files not
    /// seen before are fetched. Mutually exclusive with `wis2`.
    #[serde(default, deserialize_with = "de_trimmed_opt_url")]
    pub data_path: Option<SourceUrl>,
    /// WIS2 subscription (typically
    /// `cache/a/wis2/<centre-id>/data/core/weather/surface-based-observations/synop`).
    /// Mutually exclusive with `data_path`. Only this mode snapshots its
    /// store into `[server] state_dir` across restarts (#1002) — a
    /// `data_path` source re-reads its files — and only it has warm-up
    /// health; its `warmup` defaults to the shorter of `retention` and
    /// [`DEFAULT_WIS2_WARMUP`] (`PT24H`).
    #[serde(default)]
    pub wis2: Option<Wis2Config>,
    /// `data_path` mode: seconds between directory scans (default 60).
    #[serde(default = "default_bufr_poll_interval")]
    pub poll_interval_secs: u64,
    /// How long a report is kept, ISO 8601 duration (default `PT24H`). Also
    /// bounds accepted report times: anything older than `now - retention`
    /// (or more than an hour in the future) is rejected at ingest.
    #[serde(default = "default_bufr_retention")]
    pub retention: String,
    /// Cap on stations held; the least-recently-reporting are evicted beyond
    /// it (default 50 000 — a global SYNOP subscription is ~20 000).
    #[serde(default = "default_bufr_max_stations")]
    pub max_stations: usize,
    /// WIS2 mode: report `degraded` when no notification has been accepted
    /// for this long (ISO 8601, default `PT2H` — hourly SYNOP with slack).
    /// A quiet CAP feed is healthy; a quiet observation feed is not.
    #[serde(default = "default_bufr_stale_after")]
    pub stale_after: String,
    /// EDR `position` queries answer with the nearest station within this
    /// distance (default 25 km) — beyond it, 404.
    #[serde(default = "default_bufr_position_radius_km")]
    pub position_radius_km: f64,
    /// Whether the built-in SYNOP parameter table is loaded (default true).
    /// With `false`, only `[[bufr.parameters]]` entries are served.
    #[serde(default = "default_true")]
    pub builtin_parameters: bool,
    /// Extra / overriding parameters, matched by name against the built-in
    /// table (same name ⇒ replaces the built-in entry).
    #[serde(default)]
    pub parameters: Vec<BufrParameterConfig>,
    /// The WMS/Maps/Tiles station-symbol layers (#1204). Optional; the
    /// layers exist whenever `apis` lists a map API, with the defaults
    /// [`StationMapConfig`] documents.
    #[serde(default)]
    pub map: Option<StationMapConfig>,
}

/// One parameter of a BUFR collection: which Table B element (and, for
/// period-qualified elements, which period) feeds it.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct BufrParameterConfig {
    /// EDR parameter id (`^[a-z0-9_]+$`).
    pub name: String,
    /// Six-digit Table B descriptor `FXXYYY`, e.g. `"012101"` (air
    /// temperature). Several may be listed (first match wins).
    #[serde(default)]
    pub descriptors: Vec<String>,
    /// Unit as encoded in BUFR (Table B), e.g. `"K"`. The engine applies the
    /// mechanical display conversion of `ds_core::units` on top (K → °C,
    /// Pa → hPa, kg m-2 → mm, kg m-2 s-1 → mm/h; anything else served
    /// as-is), as engine-grib
    /// does — so name the source unit here, not the wanted one.
    pub unit: String,
    #[serde(default, deserialize_with = "de_trimmed_opt_string")]
    pub label: Option<String>,
    /// Required period (hours) for period-qualified elements — precipitation
    /// (013011), extremes (012111 / 012112), gusts (011041). Omit for
    /// instantaneous elements.
    #[serde(default)]
    pub period_hours: Option<f64>,
    #[serde(default, deserialize_with = "de_trimmed_opt_string")]
    pub observed_property: Option<String>,
}

/// Hard-fail validation for a [`BufrConfig`].
pub fn validate_bufr(id: &str, cfg: &BufrConfig) -> Result<(), crate::error::DataServerError> {
    use crate::error::DataServerError::Config;

    let has_local = cfg.data_path.is_some();
    let has_wis2 = cfg.wis2.is_some();
    if has_local && has_wis2 {
        return Err(Config(format!(
            "Collection '{id}': [bufr] 'data_path' and '[bufr.wis2]' are mutually exclusive"
        )));
    }
    if !has_local && !has_wis2 {
        return Err(Config(format!(
            "Collection '{id}': [bufr] requires either 'data_path' or a [bufr.wis2] section"
        )));
    }
    if let Some(w) = &cfg.wis2 {
        validate_wis2(id, "bufr.wis2", w)?;
    }
    if cfg.poll_interval_secs == 0 {
        return Err(Config(format!(
            "Collection '{id}': [bufr].poll_interval_secs must be > 0"
        )));
    }
    for (field, value) in [
        ("retention", &cfg.retention),
        ("stale_after", &cfg.stale_after),
    ] {
        crate::datetime::parse_iso8601_duration(value).map_err(|e| {
            Config(format!(
                "Collection '{id}': [bufr].{field} is not a valid positive ISO 8601 duration: {e}"
            ))
        })?;
    }
    if cfg.max_stations == 0 {
        return Err(Config(format!(
            "Collection '{id}': [bufr].max_stations must be > 0"
        )));
    }
    if let Some(map) = &cfg.map {
        validate_station_map(id, "bufr.map", map)?;
    }
    if !(cfg.position_radius_km > 0.0 && cfg.position_radius_km.is_finite()) {
        return Err(Config(format!(
            "Collection '{id}': [bufr].position_radius_km must be a positive number"
        )));
    }
    let mut names = std::collections::HashSet::new();
    for p in &cfg.parameters {
        if p.name.is_empty()
            || !p
                .name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        {
            return Err(Config(format!(
                "Collection '{id}': [[bufr.parameters]] name '{}' must match [a-z0-9_]+",
                p.name
            )));
        }
        if !names.insert(p.name.as_str()) {
            return Err(Config(format!(
                "Collection '{id}': [[bufr.parameters]] name '{}' is listed twice",
                p.name
            )));
        }
        if p.descriptors.is_empty() {
            return Err(Config(format!(
                "Collection '{id}': [[bufr.parameters]] '{}' needs at least one descriptor",
                p.name
            )));
        }
        for d in &p.descriptors {
            if d.len() != 6 || !d.bytes().all(|b| b.is_ascii_digit()) || !d.starts_with('0') {
                return Err(Config(format!(
                    "Collection '{id}': [[bufr.parameters]] '{}' descriptor '{d}' must be a six-digit Table B id 0XXYYY",
                    p.name
                )));
            }
        }
        if p.unit.trim().is_empty() {
            return Err(Config(format!(
                "Collection '{id}': [[bufr.parameters]] '{}' unit must not be empty",
                p.name
            )));
        }
        if let Some(h) = p.period_hours {
            if !(h > 0.0 && h.is_finite()) {
                return Err(Config(format!(
                    "Collection '{id}': [[bufr.parameters]] '{}' period_hours must be positive",
                    p.name
                )));
            }
        }
    }
    if !cfg.builtin_parameters && cfg.parameters.is_empty() {
        return Err(Config(format!(
            "Collection '{id}': [bufr] builtin_parameters = false requires at least one [[bufr.parameters]] entry"
        )));
    }
    Ok(())
}

/// Geostationary satellite imagery (`engine_type = "satellite"`, #819): one
/// collection per satellite and sector, one parameter per product (a band,
/// or a derived L2 field). Each product has its own time axis.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct SatelliteConfig {
    /// File layout and naming convention. `"goes-r"`: NOAA GOES-R ABI
    /// NetCDF-4 (L1b/L2) as published on AWS, `<product>/%Y/%j/%H/OR_…`.
    /// `"isatss"`: Himawari AHI ISatSS tiles as NOAA publishes them for
    /// Himawari-9, `AHI-L2-FLDK-ISatSS/%Y/%m/%d/%H%M/OR_<sector>-…-T<tile>_…`,
    /// one scan being 88 tile files.
    /// `"gmgsi"`: NOAA's hourly Global Mosaic of Geostationary Satellite
    /// Imagery, `GMGSI_<product>/%Y/%m/%d/%H/GLOBCOMP…_s<start>_…nc`, one
    /// global spherical-Mercator file per hour. Its values are 8-bit display
    /// counts, not physical units.
    /// `"gk2a"`: KMA GK2A AMI L1B NetCDF-4 as NOAA publishes it,
    /// `AMI/L1B/<sector>/%Y%m/%d/%H/gk2a_ami_le1b_<channel>_…_<%Y%m%d%H%M>.nc`,
    /// counts calibrated to brightness temperature on ingest.
    #[serde(default = "default_satellite_provider")]
    pub provider: String,
    /// Local directory holding the files (listed recursively). Mutually
    /// exclusive with `endpoint` + `bucket`.
    #[serde(default, deserialize_with = "de_trimmed_opt_url")]
    pub data_path: Option<SourceUrl>,
    /// S3 endpoint of a public bucket, e.g.
    /// `"https://s3.us-east-1.amazonaws.com"` (requests are unsigned).
    #[serde(default, deserialize_with = "de_trimmed_opt_url")]
    pub endpoint: Option<SourceUrl>,
    /// S3 bucket, e.g. `"noaa-goes19"`.
    #[serde(default, deserialize_with = "de_trimmed_opt_string")]
    pub bucket: Option<String>,
    /// How far back scans are discovered and served (ISO 8601, e.g.
    /// `"-PT2H"`). Required for a bucket, whose prefixes it expands (at most
    /// 24 h of GOES-R hours, 6 h of ISatSS ten-minute scans); optional for a
    /// local directory.
    #[serde(default, deserialize_with = "de_trimmed_opt_string")]
    pub time_window: Option<String>,
    #[serde(default = "default_satellite_poll_interval_secs")]
    pub poll_interval_secs: u64,
    pub products: Vec<SatelliteProductConfig>,
    /// RGB composites over the products, each served as its own layer on
    /// the scans every band it reads has (`[[satellite.composites]]`).
    #[serde(default)]
    pub composites: Vec<SatelliteCompositeConfig>,
}

/// One RGB composite of a satellite collection (`[[satellite.composites]]`),
/// served as its own layer. Unknown keys are a load error: a mistyped
/// `minus` or `gamma` would otherwise draw a subtly different picture.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SatelliteCompositeConfig {
    /// Layer name (`^[a-z0-9_]+$`), distinct from every product parameter,
    /// e.g. `"airmass"`.
    pub name: String,
    /// Human title; defaults to the recipe's title, else to the name.
    #[serde(default)]
    pub title: Option<String>,
    /// A built-in recipe, `"airmass"` or `"night_microphysics"`, instead of
    /// `red`, `green` and `blue`: it fills them from the products whose
    /// `band` it reads ([`crate::satellite_recipes`]).
    #[serde(default)]
    pub recipe: Option<String>,
    /// The red channel. Without a `recipe`, red, green and blue are all
    /// required; with one, none may be set.
    #[serde(default)]
    pub red: Option<SatelliteCompositeChannel>,
    #[serde(default)]
    pub green: Option<SatelliteCompositeChannel>,
    #[serde(default)]
    pub blue: Option<SatelliteCompositeChannel>,
}

/// One channel of a [`SatelliteCompositeConfig`], e.g.
/// `red = { parameter = "wv_6_2", minus = "wv_7_3", min = -25.0, max = 0.0 }`.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SatelliteCompositeChannel {
    /// The product parameter read, or the minuend of a difference.
    pub parameter: String,
    /// A product parameter subtracted from `parameter`, for a band
    /// difference such as WV6.2 − WV7.3.
    #[serde(default)]
    pub minus: Option<String>,
    /// Value (in the parameters' unit) that maps to intensity 0.
    pub min: f64,
    /// Value that maps to full intensity. `min > max` inverts the channel.
    pub max: f64,
    /// `intensity = stretch ^ (1 / gamma)`: above 1 brightens the low end.
    #[serde(default = "default_composite_gamma")]
    pub gamma: f64,
}

fn default_composite_gamma() -> f64 {
    1.0
}

/// One product of a satellite collection, served as one parameter.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct SatelliteProductConfig {
    /// Parameter name (`^[a-z0-9_]+$`), e.g. `"ir_10_3"`.
    pub parameter: String,
    /// Human title, e.g. `"IR 10.3 µm brightness temperature"`. It feeds
    /// the default style match (`parameter_defaults`), so name the quantity.
    pub title: String,
    /// Unit of the physical values, e.g. `"K"`. Declared here because
    /// styles resolve at load, before the first file arrives.
    pub unit: String,
    /// GOES-R product, e.g. `"ABI-L2-CMIPF"` (full-disk cloud and moisture
    /// imagery) or `"ABI-L2-ACHTF"` (full-disk cloud top temperature); for
    /// ISatSS the sector, `"HFD"` (full disk); for GMGSI the mosaic, one of
    /// [`GMGSI_PRODUCTS`] (`"LW"` is longwave IR); for GK2A the observation
    /// mode, one of [`GK2A_SECTORS`] (`"FD"` is the full disk).
    pub product: String,
    /// ABI, AHI or AMI band (1–16), for per-band products such as CMIP;
    /// required for ISatSS and GK2A (one of [`GK2A_BANDS`]); not taken by
    /// GMGSI, whose product is the band.
    #[serde(default)]
    pub band: Option<u8>,
    /// NetCDF variable holding the values, e.g. `"CMI"` or `"TEMP"`.
    pub variable: String,
}

fn default_satellite_provider() -> String {
    "goes-r".to_string()
}

/// The GMGSI mosaics NOAA publishes as `GMGSI_<product>/` (#819): longwave
/// IR (~11 µm), shortwave IR (~3.9 µm), water vapour (~6.7 µm) and visible.
/// `GMGSI_SSR` is left out: it stopped in 2025 and names its files
/// differently.
pub const GMGSI_PRODUCTS: [&str; 4] = ["LW", "SW", "WV", "VIS"];

/// The GK2A AMI observation modes served (#819): the full disk. The local
/// area (`LA`) sector is a different grid and cadence, not yet tested.
pub const GK2A_SECTORS: [&str; 1] = ["FD"];

/// The GK2A AMI bands served (#819): band 13, IR105. Brightness temperature
/// needs each channel's central wavenumber, which the files do not carry;
/// only IR105's is sourced so far (engine-satellite `ami.rs`, `CHANNELS`).
pub const GK2A_BANDS: [u8; 1] = [13];

fn default_satellite_poll_interval_secs() -> u64 {
    60
}

/// Hard-fail validation for a [`SatelliteConfig`].
pub fn validate_satellite(
    id: &str,
    cfg: &SatelliteConfig,
) -> Result<(), crate::error::DataServerError> {
    use crate::error::DataServerError::Config;

    if !matches!(
        cfg.provider.as_str(),
        "goes-r" | "isatss" | "gmgsi" | "gk2a"
    ) {
        return Err(Config(format!(
            "Collection '{id}': [satellite].provider '{}' is not supported \
             (supported: goes-r, isatss, gmgsi, gk2a)",
            cfg.provider
        )));
    }
    match (&cfg.data_path, &cfg.endpoint, &cfg.bucket) {
        (Some(_), None, None) => {}
        (None, Some(_), Some(_)) => {
            if cfg.time_window.is_none() {
                return Err(Config(format!(
                    "Collection '{id}': [satellite] with a bucket needs a time_window"
                )));
            }
        }
        _ => {
            return Err(Config(format!(
                "Collection '{id}': [satellite] needs either 'data_path' or both \
                 'endpoint' and 'bucket'"
            )))
        }
    }
    if cfg.poll_interval_secs == 0 {
        return Err(Config(format!(
            "Collection '{id}': [satellite].poll_interval_secs must be > 0"
        )));
    }
    if cfg.products.is_empty() {
        return Err(Config(format!(
            "Collection '{id}': [satellite] needs at least one [[satellite.products]] entry"
        )));
    }
    let mut seen = std::collections::HashSet::new();
    for product in &cfg.products {
        let name = &product.parameter;
        if !is_satellite_name(name) {
            return Err(Config(format!(
                "Collection '{id}': satellite parameter '{name}' must match ^[a-z0-9_]+$"
            )));
        }
        if !seen.insert(name.as_str()) {
            return Err(Config(format!(
                "Collection '{id}': satellite parameter '{name}' is listed twice"
            )));
        }
        for (field, value) in [
            ("title", &product.title),
            ("unit", &product.unit),
            ("product", &product.product),
            ("variable", &product.variable),
        ] {
            if value.trim().is_empty() {
                return Err(Config(format!(
                    "Collection '{id}': satellite parameter '{name}' needs a non-empty '{field}'"
                )));
            }
        }
        if !product
            .product
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err(Config(format!(
                "Collection '{id}': satellite product '{}' may contain only letters, digits and '-'",
                product.product
            )));
        }
        match product.band {
            Some(band) if !(1..=16).contains(&band) => {
                return Err(Config(format!(
                    "Collection '{id}': satellite parameter '{name}' band {band} is not an \
                     ABI/AHI band (1-16)"
                )));
            }
            None if cfg.provider == "isatss" => {
                return Err(Config(format!(
                    "Collection '{id}': ISatSS parameter '{name}' needs a 'band'"
                )));
            }
            _ => {}
        }
        if cfg.provider == "gmgsi" {
            validate_gmgsi_product(id, product)?;
        }
        if cfg.provider == "gk2a" {
            validate_gk2a_product(id, product)?;
        }
    }
    validate_satellite_composites(id, cfg)
}

/// A GMGSI product names its mosaic (`LW`, …), which is also its band.
fn validate_gmgsi_product(
    id: &str,
    product: &SatelliteProductConfig,
) -> Result<(), crate::error::DataServerError> {
    let name = &product.parameter;
    if product.band.is_some() {
        return Err(crate::error::DataServerError::Config(format!(
            "Collection '{id}': GMGSI parameter '{name}' takes no 'band': its product is the band"
        )));
    }
    if !GMGSI_PRODUCTS.contains(&product.product.as_str()) {
        return Err(crate::error::DataServerError::Config(format!(
            "Collection '{id}': GMGSI product '{}' is not one of {}",
            product.product,
            GMGSI_PRODUCTS.join(", ")
        )));
    }
    Ok(())
}

/// A GK2A product names its sector (`FD`) and one of the calibrated bands.
fn validate_gk2a_product(
    id: &str,
    product: &SatelliteProductConfig,
) -> Result<(), crate::error::DataServerError> {
    let name = &product.parameter;
    if !GK2A_SECTORS.contains(&product.product.as_str()) {
        return Err(crate::error::DataServerError::Config(format!(
            "Collection '{id}': GK2A product '{}' is not one of {}",
            product.product,
            GK2A_SECTORS.join(", ")
        )));
    }
    match product.band {
        Some(band) if GK2A_BANDS.contains(&band) => Ok(()),
        Some(band) => Err(crate::error::DataServerError::Config(format!(
            "Collection '{id}': GK2A parameter '{name}' band {band} is not served: brightness \
             temperature needs the channel's central wavenumber, which the files do not carry, \
             and only band 13 (IR105) has a sourced one"
        ))),
        None => Err(crate::error::DataServerError::Config(format!(
            "Collection '{id}': GK2A parameter '{name}' needs a 'band' (13, IR105)"
        ))),
    }
}

/// A satellite parameter or composite name: `^[a-z0-9_]+$`.
fn is_satellite_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// Channel names in output order, for messages.
const COMPOSITE_CHANNELS: [&str; 3] = ["red", "green", "blue"];

/// `items` as English prose joined by `conjunction`: `a`, `a and b`,
/// `a, b and c`.
fn prose_list<T: std::fmt::Display>(items: &[T], conjunction: &str) -> String {
    match items {
        [] => String::new(),
        [one] => one.to_string(),
        [init @ .., last] => {
            let init: Vec<String> = init.iter().map(ToString::to_string).collect();
            format!("{} {conjunction} {last}", init.join(", "))
        }
    }
}

/// The layer definition of a `[[satellite.composites]]` entry: its own red,
/// green and blue, or its recipe's with each band read from the product
/// that has that `band`. [`validate_satellite`] and engine-satellite both
/// build composites here, so a recipe draws exactly what its channels
/// written out would. This checks what a recipe needs; the channel rules
/// for either form are [`validate_satellite`]'s.
pub fn satellite_composite_def(
    id: &str,
    cfg: &SatelliteConfig,
    composite: &SatelliteCompositeConfig,
) -> Result<crate::map_engine::CompositeDef, crate::error::DataServerError> {
    use crate::error::DataServerError::Config;
    use crate::map_engine::{CompositeChannel, CompositeDef};
    use crate::satellite_recipes::{recipe, recipe_names, Instrument};

    let name = &composite.name;
    let prefix = format!("Collection '{id}': satellite composite '{name}'");
    let written = [&composite.red, &composite.green, &composite.blue];

    let Some(recipe_name) = &composite.recipe else {
        let channel = |i: usize| -> Result<CompositeChannel, crate::error::DataServerError> {
            let label = COMPOSITE_CHANNELS[i];
            let channel = written[i]
                .as_ref()
                .ok_or_else(|| Config(format!("{prefix} needs a '{label}' channel")))?;
            Ok(CompositeChannel {
                parameter: channel.parameter.clone(),
                minus: channel.minus.clone(),
                min: channel.min,
                max: channel.max,
                gamma: channel.gamma,
            })
        };
        return Ok(CompositeDef {
            name: name.clone(),
            title: composite.title.clone().unwrap_or_else(|| name.clone()),
            channels: [channel(0)?, channel(1)?, channel(2)?],
        });
    };

    let set: Vec<&str> = COMPOSITE_CHANNELS
        .into_iter()
        .zip(written)
        .filter(|(_, channel)| channel.is_some())
        .map(|(label, _)| label)
        .collect();
    if !set.is_empty() {
        return Err(Config(format!(
            "{prefix}: recipe '{recipe_name}' sets the red, green and blue channels itself; \
             remove the {} channel{} or the recipe",
            prose_list(&set, "and"),
            if set.len() > 1 { "s" } else { "" }
        )));
    }
    let Some(instrument) = Instrument::of_provider(&cfg.provider) else {
        return Err(Config(format!(
            "{prefix}: recipe '{recipe_name}' reads ABI or AHI brightness temperatures, \
             which provider '{}' does not serve; configure the red, green and blue \
             channels instead",
            cfg.provider
        )));
    };
    let Some(recipe) = recipe(recipe_name, instrument) else {
        return Err(Config(format!(
            "{prefix}: unknown recipe '{recipe_name}' (known: {})",
            recipe_names(instrument).join(", ")
        )));
    };

    let instrument = instrument.name();
    let mut missing = Vec::new();
    let mut parameters: Vec<(u8, &str)> = Vec::new();
    for band in recipe.bands() {
        let products: Vec<&SatelliteProductConfig> = cfg
            .products
            .iter()
            .filter(|p| p.band == Some(band))
            .collect();
        match products.as_slice() {
            [] => missing.push(band),
            [product] if !crate::units::same_unit(&product.unit, "K") => {
                return Err(Config(format!(
                    "{prefix}: recipe '{recipe_name}' reads brightness temperatures in K, \
                     but {instrument} band {band} is '{}' in '{}'",
                    product.parameter, product.unit
                )));
            }
            [product] => parameters.push((band, &product.parameter)),
            several => {
                let names: Vec<String> = several
                    .iter()
                    .map(|p| format!("'{}'", p.parameter))
                    .collect();
                return Err(Config(format!(
                    "{prefix}: recipe '{recipe_name}' reads {instrument} band {band}, which \
                     products {} each have; keep one, or configure the red, green and blue \
                     channels instead",
                    prose_list(&names, "and")
                )));
            }
        }
    }
    if !missing.is_empty() {
        return Err(Config(format!(
            "{prefix}: recipe '{recipe_name}' reads {instrument} bands {}, and no \
             [[satellite.products]] entry has 'band' = {}",
            prose_list(&recipe.bands(), "and"),
            prose_list(&missing, "or"),
        )));
    }
    let parameter = |band: u8| -> String {
        let (_, name) = parameters
            .iter()
            .find(|(b, _)| *b == band)
            .expect("every recipe band has a product");
        (*name).to_string()
    };
    Ok(CompositeDef {
        name: name.clone(),
        title: composite
            .title
            .clone()
            .unwrap_or_else(|| recipe.title.to_string()),
        channels: recipe.channels.map(|channel| CompositeChannel {
            parameter: parameter(channel.band),
            minus: channel.minus.map(parameter),
            min: channel.min,
            max: channel.max,
            gamma: channel.gamma,
        }),
    })
}

/// `[[satellite.composites]]`: unique names that are not product
/// parameters, and three channels, written out or from a recipe, reading
/// product parameters with the range and gamma rules `ds_render::composite`
/// renders by.
fn validate_satellite_composites(
    id: &str,
    cfg: &SatelliteConfig,
) -> Result<(), crate::error::DataServerError> {
    use crate::error::DataServerError::Config;

    let is_product = |name: &str| cfg.products.iter().any(|p| p.parameter == name);
    let mut seen = std::collections::HashSet::new();
    for composite in &cfg.composites {
        let name = &composite.name;
        let prefix = format!("Collection '{id}': satellite composite '{name}'");
        if !is_satellite_name(name) {
            return Err(Config(format!("{prefix} must match ^[a-z0-9_]+$")));
        }
        if !seen.insert(name.as_str()) {
            return Err(Config(format!("{prefix} is listed twice")));
        }
        if is_product(name) {
            return Err(Config(format!(
                "{prefix} has the name of a [[satellite.products]] parameter"
            )));
        }
        if composite
            .title
            .as_ref()
            .is_some_and(|t| t.trim().is_empty())
        {
            return Err(Config(format!("{prefix} has an empty 'title'")));
        }
        let def = satellite_composite_def(id, cfg, composite)?;
        for (label, channel) in COMPOSITE_CHANNELS.into_iter().zip(&def.channels) {
            for parameter in channel.parameters() {
                if !is_product(parameter) {
                    return Err(Config(format!(
                        "{prefix} {label} channel reads '{parameter}', which is not a \
                         [[satellite.products]] parameter"
                    )));
                }
            }
            if channel.minus.as_ref() == Some(&channel.parameter) {
                return Err(Config(format!(
                    "{prefix} {label} channel subtracts '{}' from itself",
                    channel.parameter
                )));
            }
            if !channel.min.is_finite() || !channel.max.is_finite() || channel.min == channel.max {
                return Err(Config(format!(
                    "{prefix} {label} channel: min and max must be finite and differ, got {} and {}",
                    channel.min, channel.max
                )));
            }
            if !channel.gamma.is_finite() || channel.gamma <= 0.0 {
                return Err(Config(format!(
                    "{prefix} {label} channel: gamma must be finite and greater than 0, got {}",
                    channel.gamma
                )));
            }
        }
    }
    Ok(())
}

/// CF-NetCDF gridded data (`engine_type = "netcdf"`, #1067): one file family
/// of a model or analysis, such as MEPS's per-lead surface files. Every file
/// carries the collection's variables on one grid; a file's valid times come
/// from its `time` variable and its model run from `forecast_reference_time`
/// (files without one form a single timeline without runs). Unknown keys are
/// a load error: a mistyped `variables` would serve every variable.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct NetcdfConfig {
    /// Local directory holding the files, read non-recursively; or an
    /// `http(s)://` URL under which the files are found by template probing
    /// (`prefix_pattern`, `filename_template`, `run_hours`, `leads`,
    /// `time_window`) and read in place by HTTP range, as MEPS on
    /// thredds.met.no's fileServer, which cannot be listed.
    #[serde(default, deserialize_with = "de_trimmed_opt_url")]
    pub data_path: Option<SourceUrl>,
    /// The files' names, as a strftime template with `{run}` for the run
    /// hour and `{lead}` for a two-digit lead, as MET Norway's
    /// `meps_sfc_{lead}_%Y%m%dT{run}Z.nc` (`ds_storage::discovery`'s
    /// vocabulary): a whole name must match. Default: every name ending in
    /// `.nc`. Names a publisher writes before renaming a finished file
    /// (`.name`, `*.tmp`, `*.part`) are always skipped. The name only
    /// selects a file and orders the opening, newest first: its valid times
    /// and run come from its own variables.
    #[serde(default, deserialize_with = "de_trimmed_opt_string")]
    pub filename_template: Option<String>,
    /// Serve only these variables, in this order; the first is the default
    /// layer. A file missing one is skipped. Default: every variable on the
    /// first file's grid (MEPS sfc has 221).
    #[serde(default)]
    pub variables: Option<Vec<String>>,
    /// Layer titles by variable name, in place of the file's `long_name`,
    /// e.g. `{ precipitation_amount_acc = "Precipitation since run start" }`.
    #[serde(default)]
    pub titles: BTreeMap<String, String>,
    /// Ensemble member read from files with an ensemble dimension
    /// (`standard_name = "realization"`), by index.
    #[serde(default)]
    pub member: u32,
    /// Model runs kept, newest first (each one a WMS `reference_time`
    /// value). In a local directory the newest run is kept on top of them
    /// while its files still arrive (#1564).
    #[serde(default = "default_netcdf_max_runs")]
    pub max_runs: usize,
    /// Most files kept open, over all runs: older runs, or without runs the
    /// files of the oldest times, are dropped first.
    #[serde(default = "default_netcdf_max_files")]
    pub max_files: usize,
    #[serde(default = "default_netcdf_poll_interval_secs")]
    pub poll_interval_secs: u64,
    /// Remote only: the strftime prefix under `data_path` of one run's
    /// files, with `{run}` for the run hour, as MEPS's
    /// `%Y/%m/%d/{run}/member_00/`. Default: none, the files lie directly
    /// under `data_path`.
    #[serde(default, deserialize_with = "de_trimmed_opt_string")]
    pub prefix_pattern: Option<String>,
    /// Remote only, required: the hours (0-23) model runs start at each
    /// day, as MEPS's `[0, 3, 6, 9, 12, 15, 18, 21]`.
    #[serde(default)]
    pub run_hours: Option<Vec<u32>>,
    /// Remote only: the leads `{lead}` stands for in `filename_template`,
    /// written with two digits; the first is the run's sentinel, the one
    /// file probed until the run appears. Required with `{lead}`.
    #[serde(default)]
    pub leads: Option<Vec<u32>>,
    /// Remote only, required: how far back from now runs are probed, an
    /// ISO 8601 duration such as `-PT12H` (the sign is ignored).
    #[serde(default, deserialize_with = "de_trimmed_opt_string")]
    pub time_window: Option<String>,
    /// Remote only: a file is used once two polls see the same size and
    /// `Last-Modified`, or at once when its `Last-Modified` is this old.
    /// ISO 8601. Default `PT10M`.
    #[serde(default, deserialize_with = "de_trimmed_opt_string")]
    pub min_age: Option<String>,
    /// Remote only: a run whose leads have not all settled is served
    /// without the missing ones this long after its first file appeared,
    /// with a WARN naming them. ISO 8601. Default `PT30M`.
    #[serde(default, deserialize_with = "de_trimmed_opt_string")]
    pub run_grace: Option<String>,
    /// Remote only: variables whose fields of the newest run each poll
    /// fetches before any request asks, into the compressed-chunk cache.
    /// A MEPS variable costs about 100 MB per run. Default: none.
    #[serde(default)]
    pub prewarm_variables: Vec<String>,
    /// Serve the per-step amount of each run-start accumulation (#1165): a
    /// variable named `<name>_acc` served in mm (kg m-2 or mm stored), such
    /// as MEPS's `precipitation_amount_acc`, also gives `<name>`, the
    /// difference of consecutive steps of one run clamped at zero. Default
    /// on; `false` opts out, as `derive_wind` does for wind.
    #[serde(default = "default_true")]
    pub derive_per_step: bool,
    /// Remote only: the THREDDS `catalog.xml` of the directory `data_path`
    /// names, such as
    /// `https://thredds.met.no/thredds/catalog/meps25epsarchive/catalog.xml`
    /// for `…/thredds/fileServer/meps25epsarchive/` (#1170). The files are
    /// then looked up in the catalogs of their run directories, reached
    /// through `catalogRef`s within `time_window`, instead of HEADed one by
    /// one. The template fields still name the files to pick and are
    /// required as without it; the settling rules are the same. Each file
    /// listed is HEADed once for its exact size, which a catalog rounds.
    /// Default: none, HEAD probing.
    #[serde(default, deserialize_with = "de_trimmed_opt_url")]
    pub catalog_url: Option<SourceUrl>,
    /// Remote only: how the files are read (#1264). `"http"` (the default):
    /// in place by HTTP range from a file server, `data_path` being its
    /// directory (`…/thredds/fileServer/…`). `"opendap"`: through OPeNDAP
    /// (DAP2), `data_path` being the OPeNDAP directory
    /// (`…/thredds/dodsC/…`), as thredds.met.no serves MEPS since
    /// 2026-10-22; needs a `catalog_url`, through whose `OpenDAP` service
    /// the files are found.
    #[serde(default)]
    pub access: Option<NetcdfAccess>,
}

/// How a remote NetCDF collection's files are read ([`NetcdfConfig::access`]).
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum NetcdfAccess {
    /// In place by HTTP range, from a file server.
    #[default]
    Http,
    /// Through OPeNDAP (DAP2): metadata from `.dds` and `.das`, values from
    /// `.dods` hyperslabs.
    Opendap,
}

impl NetcdfConfig {
    /// Whether `data_path` is an `http(s)://` URL, read by HTTP range or
    /// through OPeNDAP ([`Self::access`]).
    pub fn is_remote(&self) -> bool {
        self.data_path.as_deref().is_some_and(|path| {
            let lower = path.get(..8).unwrap_or(path).to_ascii_lowercase();
            lower.starts_with("http://") || lower.starts_with("https://")
        })
    }

    /// How the files are read: [`NetcdfAccess::Http`] unless `access` says
    /// otherwise.
    pub fn access(&self) -> NetcdfAccess {
        self.access.unwrap_or_default()
    }
}

fn default_netcdf_max_runs() -> usize {
    4
}

fn default_netcdf_max_files() -> usize {
    1024
}

fn default_netcdf_poll_interval_secs() -> u64 {
    60
}

/// Hard-fail validation for a [`NetcdfConfig`]. The `filename_template` is
/// parsed by engine-netcdf, through ds-storage's `FilenameMatcher`.
pub fn validate_netcdf(id: &str, cfg: &NetcdfConfig) -> Result<(), crate::error::DataServerError> {
    use crate::error::DataServerError::Config;

    let Some(data_path) = cfg.data_path.as_deref().filter(|path| !path.is_empty()) else {
        return Err(Config(format!(
            "Collection '{id}': [netcdf] needs a 'data_path' directory or http(s) URL"
        )));
    };
    if cfg.is_remote() {
        validate_netcdf_remote(id, cfg)?;
    } else {
        if data_path.contains("://") {
            return Err(Config(format!(
                "Collection '{id}': [netcdf].data_path '{}' is neither a local \
                 directory nor an http(s) URL",
                crate::redact::url(data_path)
            )));
        }
        let remote_only = [
            ("prefix_pattern", cfg.prefix_pattern.is_some()),
            ("run_hours", cfg.run_hours.is_some()),
            ("leads", cfg.leads.is_some()),
            ("time_window", cfg.time_window.is_some()),
            ("min_age", cfg.min_age.is_some()),
            ("run_grace", cfg.run_grace.is_some()),
            ("prewarm_variables", !cfg.prewarm_variables.is_empty()),
            ("catalog_url", cfg.catalog_url.is_some()),
            ("access", cfg.access.is_some()),
        ];
        if let Some((field, _)) = remote_only.iter().find(|(_, set)| *set) {
            return Err(Config(format!(
                "Collection '{id}': [netcdf].{field} applies to an http(s) data_path only"
            )));
        }
    }
    if cfg.filename_template.as_deref() == Some("") {
        return Err(Config(format!(
            "Collection '{id}': [netcdf].filename_template must not be empty; omit it for '*.nc'"
        )));
    }
    for (field, value) in [("max_runs", cfg.max_runs), ("max_files", cfg.max_files)] {
        if value == 0 {
            return Err(Config(format!(
                "Collection '{id}': [netcdf].{field} must be > 0"
            )));
        }
    }
    if cfg.poll_interval_secs == 0 {
        return Err(Config(format!(
            "Collection '{id}': [netcdf].poll_interval_secs must be > 0"
        )));
    }
    if let Some(variables) = &cfg.variables {
        if variables.is_empty() {
            return Err(Config(format!(
                "Collection '{id}': [netcdf].variables must not be empty; omit it to serve \
                 every variable"
            )));
        }
        let mut seen = std::collections::HashSet::new();
        for name in variables {
            if name.trim().is_empty() || name.trim() != name {
                return Err(Config(format!(
                    "Collection '{id}': [netcdf].variables entry '{name}' must be a variable \
                     name without surrounding spaces"
                )));
            }
            if !seen.insert(name.as_str()) {
                return Err(Config(format!(
                    "Collection '{id}': [netcdf].variables lists '{name}' twice"
                )));
            }
        }
    }
    for (name, title) in &cfg.titles {
        if title.trim().is_empty() {
            return Err(Config(format!(
                "Collection '{id}': [netcdf].titles entry '{name}' must not be empty"
            )));
        }
        if let Some(variables) = &cfg.variables {
            if !variables.contains(name) {
                return Err(Config(format!(
                    "Collection '{id}': [netcdf].titles names '{name}', which is not in \
                     [netcdf].variables"
                )));
            }
        }
    }
    Ok(())
}

/// The remote fields of a [`NetcdfConfig`] with an `http(s)://`
/// `data_path`. The prefix pattern and filename template are checked
/// against the run hours and leads by engine-netcdf, through ds-storage's
/// `TemplateProber`.
fn validate_netcdf_remote(
    id: &str,
    cfg: &NetcdfConfig,
) -> Result<(), crate::error::DataServerError> {
    use crate::error::DataServerError::Config;

    let template = cfg.filename_template.as_deref().unwrap_or_default();
    if template.is_empty() {
        return Err(Config(format!(
            "Collection '{id}': [netcdf] with an http(s) data_path needs a filename_template: \
             the files are found by name, the server cannot be listed"
        )));
    }
    let run_hours = cfg.run_hours.as_deref().unwrap_or_default();
    if run_hours.is_empty() || run_hours.iter().any(|&hour| hour > 23) {
        return Err(Config(format!(
            "Collection '{id}': [netcdf].run_hours must list the run hours, each 0-23"
        )));
    }
    if run_hours
        .iter()
        .collect::<std::collections::BTreeSet<_>>()
        .len()
        != run_hours.len()
    {
        return Err(Config(format!(
            "Collection '{id}': [netcdf].run_hours lists an hour twice"
        )));
    }
    let with_lead = template.contains("{lead}");
    match &cfg.leads {
        Some(leads) if !with_lead => {
            return Err(Config(format!(
                "Collection '{id}': [netcdf].leads needs {{lead}} in the filename_template \
                 (found {} leads)",
                leads.len()
            )));
        }
        None if with_lead => {
            return Err(Config(format!(
                "Collection '{id}': [netcdf].filename_template names {{lead}}, so leads must \
                 list them"
            )));
        }
        Some(leads) => {
            if leads.is_empty() || leads.iter().any(|&lead| lead > 99) {
                return Err(Config(format!(
                    "Collection '{id}': [netcdf].leads must list leads of two digits, 0-99"
                )));
            }
            if leads
                .iter()
                .collect::<std::collections::BTreeSet<_>>()
                .len()
                != leads.len()
            {
                return Err(Config(format!(
                    "Collection '{id}': [netcdf].leads lists a lead twice"
                )));
            }
        }
        None => {}
    }
    let window = cfg.time_window.as_deref().ok_or_else(|| {
        Config(format!(
            "Collection '{id}': [netcdf] with an http(s) data_path needs a time_window, \
             such as \"-PT12H\""
        ))
    })?;
    let durations = [
        (
            "time_window",
            Some(window.strip_prefix('-').unwrap_or(window)),
        ),
        ("min_age", cfg.min_age.as_deref()),
        ("run_grace", cfg.run_grace.as_deref()),
    ];
    for (field, value) in durations {
        if let Some(value) = value {
            crate::datetime::parse_iso8601_duration(value)
                .map_err(|e| Config(format!("Collection '{id}': [netcdf].{field}: {e}")))?;
        }
    }
    if let Some(url) = cfg.catalog_url.as_deref() {
        validate_netcdf_catalog_url(id, url)?;
    }
    if cfg.access() == NetcdfAccess::Opendap {
        if cfg.catalog_url.is_none() {
            return Err(Config(format!(
                "Collection '{id}': [netcdf].access = \"opendap\" needs a catalog_url: OPeNDAP \
                 files are found through the THREDDS catalogs' OpenDAP service, not by HEAD"
            )));
        }
        let data_path = cfg.data_path.as_deref().unwrap_or_default();
        if data_path.contains(['?', '#']) {
            return Err(Config(format!(
                "Collection '{id}': [netcdf].data_path '{}' must have no query or \
                 fragment with access = \"opendap\": a read's query is its constraint",
                crate::redact::url(data_path)
            )));
        }
    }
    let mut seen = std::collections::HashSet::new();
    for name in &cfg.prewarm_variables {
        if !seen.insert(name.as_str()) {
            return Err(Config(format!(
                "Collection '{id}': [netcdf].prewarm_variables lists '{name}' twice"
            )));
        }
        if let Some(variables) = &cfg.variables {
            if !variables.contains(name) {
                return Err(Config(format!(
                    "Collection '{id}': [netcdf].prewarm_variables names '{name}', which is \
                     not in [netcdf].variables"
                )));
            }
        }
    }
    Ok(())
}

/// A `catalog_url`: an http(s) URL of a THREDDS catalog document, the
/// `.xml` and not the `.html` page browsers are shown, without a query or
/// fragment. engine-netcdf parses it whole through ds-storage's
/// `CatalogProber`.
fn validate_netcdf_catalog_url(id: &str, url: &str) -> Result<(), crate::error::DataServerError> {
    use crate::error::DataServerError::Config;

    let invalid = |why: &str| {
        Config(format!(
            "Collection '{id}': [netcdf].catalog_url '{}' {why}",
            crate::redact::url(url)
        ))
    };
    let lower = url.to_ascii_lowercase();
    let Some(rest) = ["https://", "http://"]
        .iter()
        .find_map(|scheme| lower.strip_prefix(scheme))
    else {
        return Err(invalid("must be an http(s) URL"));
    };
    if url.contains(['?', '#']) {
        return Err(invalid(
            "must name the catalog.xml itself, without a query or fragment",
        ));
    }
    let path = rest.split_once('/').map_or("", |(_, path)| path);
    if !path.ends_with(".xml") {
        return Err(invalid(
            "must name a THREDDS catalog's .xml, such as …/thredds/catalog/<dir>/catalog.xml \
             (the .html page is for browsers)",
        ));
    }
    Ok(())
}

/// Default WIS2 Global Broker (Météo-France). Any Global Broker carries the
/// full notification stream, so the choice only affects latency.
pub const DEFAULT_WIS2_BROKER: &str = "mqtts://globalbroker.meteo.fr:8883";
/// Floor for `[cap] poll_interval_secs` when the source is `[cap.wis2]`: the
/// engine rebuilds a dirty catalog at most this often (engine-cap derives its
/// `WIS2_DIRTY_REBUILD` from it), and every rebuild advances `as_of`, the
/// TIME-less WMS cache key — so nothing may ask for rebuilds closer together
/// than this.
pub const CAP_WIS2_MIN_POLL_INTERVAL_SECS: u64 = 5;
/// Default WIS2 Global Broker credentials — public by design (WMO publishes
/// them); only ever overridden for a private broker.
pub const DEFAULT_WIS2_USERNAME: &str = "everyone";

fn default_wis2_broker() -> SourceUrl {
    DEFAULT_WIS2_BROKER.into()
}

fn default_wis2_username() -> String {
    DEFAULT_WIS2_USERNAME.to_string()
}

fn default_wis2_password() -> String {
    "everyone".to_string()
}

fn default_wis2_session_expiry_secs() -> u32 {
    900
}

fn default_wis2_keep_alive_secs() -> u64 {
    30
}

fn default_wis2_max_download_bytes() -> u64 {
    8 * 1024 * 1024
}

fn default_wis2_dedup_window() -> String {
    "PT1H".to_string()
}

fn default_wis2_degrade_after_secs() -> u64 {
    120
}

/// A WMO WIS2 subscription: which Global Broker to connect to and which
/// topics to consume. Shared by every engine that ingests data through WIS2
/// notifications (`[collections.cap.wis2]`, `[collections.bufr.wis2]`, and
/// `[collections.grib.wis2]` as [`GribWis2Config`]); the client lives in the `ds-wis2` crate.
///
/// The Global Brokers are public: `everyone` / `everyone` is the documented
/// read-only account, which is why a literal `password` is acceptable here
/// (unlike database DSNs). `password_env` exists for private brokers.
#[derive(Clone, Deserialize, PartialEq)]
pub struct Wis2Config {
    /// Broker URL, `mqtts://host[:port]` (TLS, default) or `mqtt://host[:port]`.
    #[serde(default = "default_wis2_broker")]
    pub broker: SourceUrl,
    /// MQTT username (default `everyone`).
    #[serde(default = "default_wis2_username")]
    pub username: String,
    /// MQTT password (default `everyone`). Ignored when `password_env` is set.
    #[serde(default = "default_wis2_password")]
    pub password: String,
    /// Name of an environment variable holding the password (wins over
    /// `password`). Use this for any non-public broker.
    #[serde(default, deserialize_with = "de_trimmed_opt_string")]
    pub password_env: Option<String>,
    /// MQTT topic filters to subscribe to (QoS 1). Each must start with
    /// `cache/` or `origin/` (the WIS2 topic hierarchy roots); shared
    /// subscriptions (`$share/…`) are rejected because every MeteoCore
    /// replica keeps its own in-memory store and needs the full stream.
    #[serde(default)]
    pub topics: Vec<String>,
    /// Prefix of the generated MQTT client id (`{prefix}-{collection}-{random}`;
    /// default `meteocore`). The random suffix keeps replicas from evicting
    /// each other's sessions.
    #[serde(default, deserialize_with = "de_trimmed_opt_string")]
    pub client_id_prefix: Option<String>,
    /// MQTT 5 session expiry in seconds (default 900). A short reconnect
    /// resumes the QoS-1 backlog the broker queued meanwhile; `0` = clean
    /// start on every connect. Capped at one day so a retired replica does
    /// not leave a long-lived orphan session on a public broker.
    #[serde(default = "default_wis2_session_expiry_secs")]
    pub session_expiry_secs: u32,
    /// MQTT keep-alive interval in seconds (default 30).
    #[serde(default = "default_wis2_keep_alive_secs")]
    pub keep_alive_secs: u64,
    /// Optional URL-prefix allowlist for notification downloads (each entry
    /// `https://…/`). Empty = the default policy (https only, public DNS
    /// host, no redirects, no proxy). Non-empty = the parsed link must ALSO
    /// match a prefix —
    /// recommended for `origin/` subscriptions, whose canonical links point at
    /// arbitrary producer servers rather than the Global Caches.
    #[serde(default)]
    pub download_allowlist: Vec<SourceUrl>,
    /// Cap on a single downloaded (or inline-decoded) payload in bytes
    /// (default 8 MiB).
    #[serde(default = "default_wis2_max_download_bytes")]
    pub max_download_bytes: u64,
    /// How long to remember a `data_id` for duplicate suppression, ISO 8601
    /// duration (default `PT1H`; the WIS2 guide recommends at least 60 min —
    /// every notification is republished once per Global Cache).
    #[serde(default = "default_wis2_dedup_window")]
    pub dedup_window: String,
    /// Seconds the broker connection may be down before the collection is
    /// reported `degraded` (default 120).
    #[serde(default = "default_wis2_degrade_after_secs")]
    pub degrade_after_secs: u64,
    /// Health after a cold start (#1000, #1002): a collection whose
    /// in-memory store starts empty (no `[server] state_dir` snapshot
    /// restored) reports `degraded` ("warming up after cold start: N alerts
    /// received", "… N reports received") for this long after its
    /// subscription first comes up — standing warnings only return as their
    /// producers republish them, and observations are never republished, so
    /// a store's history is complete again only after a full window (for
    /// CAP, and for BUFR when `warmup` equals `retention`). A
    /// snapshot last written longer than this ago (the server was down that
    /// long) is restored but restarts the warm-up ("warming up after a long
    /// outage"). ISO 8601 duration. Default: [`DEFAULT_WIS2_WARMUP`]
    /// (`PT24H`) for `[cap.wis2]` ([`Self::warmup_duration`]); for
    /// `[bufr.wis2]` the shorter of that and the collection's `retention`,
    /// so a retention longer than a day is still filling its older part
    /// when the warm-up ends (a week-long one would otherwise report
    /// `degraded` for a week). An explicit value is used as given.
    #[serde(default, deserialize_with = "de_trimmed_opt_string")]
    pub warmup: Option<String>,
}

/// Prints no password but the public account's documented one (#1609).
impl std::fmt::Debug for Wis2Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Exhaustive, so a new field is shown or redacted on purpose.
        let Self {
            broker,
            username,
            password,
            password_env,
            topics,
            client_id_prefix,
            session_expiry_secs,
            keep_alive_secs,
            download_allowlist,
            max_download_bytes,
            dedup_window,
            degrade_after_secs,
            warmup,
        } = self;
        f.debug_struct("Wis2Config")
            .field("broker", broker)
            .field("username", username)
            .field(
                "password",
                match password {
                    public if *public == default_wis2_password() => public,
                    _ => &REDACTED,
                },
            )
            .field("password_env", &password_env.as_deref().map(shown_env_var))
            .field("topics", topics)
            .field("client_id_prefix", client_id_prefix)
            .field("session_expiry_secs", session_expiry_secs)
            .field("keep_alive_secs", keep_alive_secs)
            .field("download_allowlist", download_allowlist)
            .field("max_download_bytes", max_download_bytes)
            .field("dedup_window", dedup_window)
            .field("degrade_after_secs", degrade_after_secs)
            .field("warmup", warmup)
            .finish()
    }
}

/// Default `[….wis2] warmup`: a day covers the daily republication cycle
/// of standing warnings. `[bufr.wis2]` caps it at the collection's
/// `retention` (engine-bufr resolves that).
pub const DEFAULT_WIS2_WARMUP: &str = "PT24H";

impl Default for Wis2Config {
    fn default() -> Self {
        Wis2Config {
            broker: default_wis2_broker(),
            username: default_wis2_username(),
            password: default_wis2_password(),
            password_env: None,
            topics: Vec::new(),
            client_id_prefix: None,
            session_expiry_secs: default_wis2_session_expiry_secs(),
            keep_alive_secs: default_wis2_keep_alive_secs(),
            download_allowlist: Vec::new(),
            max_download_bytes: default_wis2_max_download_bytes(),
            dedup_window: default_wis2_dedup_window(),
            degrade_after_secs: default_wis2_degrade_after_secs(),
            warmup: None,
        }
    }
}

impl Wis2Config {
    /// The configured `warmup`, else [`DEFAULT_WIS2_WARMUP`]: CAP's
    /// warm-up. `[bufr.wis2]` caps the default at `retention` on top
    /// (engine-bufr).
    pub fn warmup_duration(&self) -> Result<chrono::Duration, crate::error::DataServerError> {
        crate::datetime::parse_iso8601_duration(
            self.warmup.as_deref().unwrap_or(DEFAULT_WIS2_WARMUP),
        )
    }

    /// Split `broker` into `(tls, host, port)`. Only valid after
    /// [`validate_wis2`] has accepted the config.
    pub fn broker_parts(&self) -> Option<(bool, String, u16)> {
        let (tls, rest) = match (
            self.broker.strip_prefix("mqtts://"),
            self.broker.strip_prefix("mqtt://"),
        ) {
            (Some(r), _) => (true, r),
            (None, Some(r)) => (false, r),
            (None, None) => return None,
        };
        let rest = rest.trim_end_matches('/');
        let (host, port) = match rest.rsplit_once(':') {
            Some((h, p)) => (h, p.parse::<u16>().ok().filter(|&p| p != 0)?),
            None => (rest, if tls { 8883 } else { 1883 }),
        };
        if host.is_empty() || host.contains(['/', ':', '@']) {
            return None;
        }
        Some((tls, host.to_string(), port))
    }
}

/// Hard-fail validation for a [`Wis2Config`]. `section` names the TOML table
/// for the error message (e.g. `cap.wis2`).
pub fn validate_wis2(
    id: &str,
    section: &str,
    cfg: &Wis2Config,
) -> Result<(), crate::error::DataServerError> {
    use crate::error::DataServerError::Config;

    if cfg.broker_parts().is_none() {
        return Err(Config(format!(
            "Collection '{id}': [{section}].broker must be mqtts://host[:port] or mqtt://host[:port] (got '{}')",
            crate::redact::url(&cfg.broker)
        )));
    }
    if cfg.username.trim().is_empty() {
        return Err(Config(format!(
            "Collection '{id}': [{section}].username must not be empty"
        )));
    }
    if let Some(env) = &cfg.password_env {
        if !is_valid_env_var_name(env) {
            return Err(Config(format!(
                "Collection '{id}': [{section}].password_env is not a valid environment variable name; \
                 it names the variable, never the password itself"
            )));
        }
    }
    if cfg.topics.is_empty() {
        return Err(Config(format!(
            "Collection '{id}': [{section}].topics must list at least one WIS2 topic filter"
        )));
    }
    for t in &cfg.topics {
        let t = t.trim();
        if t.is_empty() || t.chars().any(|c| c.is_whitespace() || c == '\0') {
            return Err(Config(format!(
                "Collection '{id}': [{section}].topics entries must be non-empty MQTT topic filters without whitespace"
            )));
        }
        if t.starts_with("$share/") {
            return Err(Config(format!(
                "Collection '{id}': [{section}].topics '{t}': shared subscriptions are not supported (every replica needs the full stream)"
            )));
        }
        if !(t.starts_with("cache/") || t.starts_with("origin/")) {
            return Err(Config(format!(
                "Collection '{id}': [{section}].topics '{t}' must start with 'cache/' or 'origin/' (WIS2 topic hierarchy roots)"
            )));
        }
    }
    if let Some(p) = &cfg.client_id_prefix {
        if p.is_empty()
            || !p
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(Config(format!(
                "Collection '{id}': [{section}].client_id_prefix must be non-empty [A-Za-z0-9_-]"
            )));
        }
    }
    if cfg.session_expiry_secs > 86_400 {
        return Err(Config(format!(
            "Collection '{id}': [{section}].session_expiry_secs must be <= 86400"
        )));
    }
    if cfg.keep_alive_secs == 0 || cfg.keep_alive_secs > 3600 {
        return Err(Config(format!(
            "Collection '{id}': [{section}].keep_alive_secs must be in 1..=3600"
        )));
    }
    // https only: the download policy rejects every non-https URL before the
    // allowlist is consulted, so an `http://` prefix could never match.
    for entry in &cfg.download_allowlist {
        if !entry.starts_with("https://") || !entry.ends_with('/') {
            return Err(Config(format!(
                "Collection '{id}': [{section}].download_allowlist entry '{}' must be an https:// URL prefix ending with '/'",
                crate::redact::url(entry)
            )));
        }
    }
    if cfg.max_download_bytes == 0 {
        return Err(Config(format!(
            "Collection '{id}': [{section}].max_download_bytes must be > 0"
        )));
    }
    crate::datetime::parse_iso8601_duration(&cfg.dedup_window).map_err(|e| {
        Config(format!(
            "Collection '{id}': [{section}].dedup_window is not a valid positive ISO 8601 duration: {e}"
        ))
    })?;
    if cfg.degrade_after_secs == 0 {
        return Err(Config(format!(
            "Collection '{id}': [{section}].degrade_after_secs must be > 0"
        )));
    }
    if let Some(w) = &cfg.warmup {
        crate::datetime::parse_iso8601_duration(w).map_err(|e| {
            Config(format!(
                "Collection '{id}': [{section}].warmup is not a valid positive ISO 8601 duration: {e}"
            ))
        })?;
    }
    Ok(())
}

/// Configuration for the CAP (Common Alerting Protocol) v1.2 alert engine
/// (`engine_type = "cap"`).
///
/// The source is **exactly one** of a local directory of CAP `.xml` files
/// (`data_path`) or an Atom/RSS feed whose entries link to individual CAP
/// documents (`feed_url`, the MeteoAlarm / US-NWS pattern). Each alert area
/// becomes one OGC API Features feature and is rendered into the WMS/Maps/Tiles
/// alert layer as a severity-shaded polygon. See the "CAP Engine Notes" section
/// in `CLAUDE.md`.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct CapConfig {
    /// Local directory of CAP `.xml` files. Mutually exclusive with `feed_url`.
    #[serde(default, deserialize_with = "de_trimmed_opt_url")]
    pub data_path: Option<SourceUrl>,
    /// Atom/RSS feed URL whose entries link to individual CAP documents.
    /// Mutually exclusive with `data_path`; must be `http(s)`.
    #[serde(default, deserialize_with = "de_trimmed_opt_url")]
    pub feed_url: Option<SourceUrl>,
    /// Poll interval in seconds for re-scanning the directory / re-fetching the
    /// feed. Default: 300.
    #[serde(default = "default_cap_poll_interval")]
    pub poll_interval_secs: u64,
    /// Which `<info>` language to expose when an alert carries multiple
    /// translations (CAP `<info><language>`, a BCP 47 / RFC 3066 tag). When set,
    /// the matching `<info>` is preferred; when absent or unmatched, the first
    /// `<info>` is used. Empty string is rejected at config load.
    #[serde(default, deserialize_with = "de_trimmed_opt_string")]
    pub language: Option<String>,
    /// CAP `<status>` values to serve (case-insensitive). Default `["Actual"]`,
    /// dropping `Test`/`Exercise`/`Draft`/`System` alerts. An empty list serves
    /// every status.
    #[serde(default = "default_status_filter")]
    pub status_filter: Vec<String>,
    /// Validity window applied when an info has no `<expires>` — an ISO 8601
    /// positive duration (e.g. `"PT24H"`, `"P1D"`) added to the onset/effective
    /// time. When absent, a missing `<expires>` means open-ended (active until
    /// superseded).
    #[serde(default, deserialize_with = "de_trimmed_opt_string")]
    pub default_ttl: Option<String>,
    /// Number of polygon vertices used to approximate a CAP `<circle>` as an
    /// N-gon on the geodesic. Default: 64.
    #[serde(default = "default_circle_segments")]
    pub circle_segments: u32,
    /// Optional GeoJSON `FeatureCollection` mapping zone codes → polygons, used
    /// to give geometry to geocode-only areas (e.g. MeteoAlarm's EMMA_ID zones,
    /// which carry no inline `<polygon>`). Without it such areas have null
    /// geometry (listed in Features, absent from the map, no spatial extent).
    #[serde(default, deserialize_with = "de_trimmed_opt_string")]
    pub geocode_geometry: Option<String>,
    /// The GeoJSON feature property holding the zone code matched against CAP
    /// `<geocode>` values. Default `"code"`.
    #[serde(default = "default_geocode_property")]
    pub geocode_property: String,
    /// Restrict geocode resolution to CAP `<geocode>` entries with this
    /// `<valueName>` (e.g. `"EMMA_ID"`); unset resolves against any geocode value.
    #[serde(default, deserialize_with = "de_trimmed_opt_string")]
    pub geocode_value_name: Option<String>,
    /// SSRF guard for feed mode: extra URL **prefixes** an entry link may match
    /// to be fetched, *in addition to* the feed's own origin (which is always
    /// allowed). An entry link whose origin differs from the feed's and matches
    /// no prefix here is dropped with a WARN — so a compromised feed cannot pivot
    /// the server to `http://169.254.169.254/…` or any internal host. Mirrors the
    /// GeoTIFF STAC `stac_asset_allowlist`. Each entry must be an `http(s)` URL
    /// prefix **ending in `/`** (enforced at load) so a prefix can't widen — e.g.
    /// `https://cdn/cap/` must not also admit `https://cdn/cap-staging/`. Empty
    /// (default) ⇒ entry links must share the feed's origin.
    #[serde(default)]
    pub feed_allowlist: Vec<SourceUrl>,
    /// Third source mode: a WIS2 Global Broker subscription (mutually
    /// exclusive with `data_path` / `feed_url`). Alerts are pushed as
    /// notifications, accumulated in memory, superseded/cancelled per CAP
    /// `<references>`, and evicted after they expire. See
    /// `crates/engine-cap/CLAUDE.md` "WIS2 mode".
    #[serde(default)]
    pub wis2: Option<Wis2Config>,
    /// WIS2 mode: keep an alert this long past its resolved validity end
    /// (`<expires>`, else onset + `default_ttl`) before evicting it from the
    /// accumulator. ISO 8601 duration, default `PT1H`.
    #[serde(default = "default_cap_retention_grace")]
    pub retention_grace: String,
    /// WIS2 mode: hard cap on alerts held in memory; the oldest-received are
    /// evicted first. Default 10 000.
    #[serde(default = "default_cap_max_alerts")]
    pub max_alerts: usize,
    /// WIS2 mode: follow a notification's `rel=geometry` link (a GeoJSON
    /// Feature with the exact area polygon, as published by the MeteoAlarm
    /// hub) to give geometry to geocode-only areas. Default `true`.
    #[serde(default = "default_true")]
    pub geometry_links: bool,
    /// WIS2 mode: as a last resort, use the notification's own bbox polygon
    /// for an area that still has no geometry. Default `false` — a bounding
    /// box drawn as the warning area is misleading; opt in per feed.
    #[serde(default)]
    pub bbox_fallback: bool,
}

fn default_true() -> bool {
    true
}

fn default_cap_retention_grace() -> String {
    "PT1H".to_string()
}

fn default_cap_max_alerts() -> usize {
    10_000
}

/// Resampling method for the ODIM **PVOL** (`engine_type = "odim-volume"`)
/// Cartesian render — i.e. how the polar `(range, azimuth)` field is sampled
/// onto WMS/Maps/Tiles output pixels.
///
/// Only the per-site PVOL map render (`polar_sample`) reads this. The COMP
/// composite render is always nearest-neighbour, and all EDR position/area
/// queries are always nearest (a point query wants the measured value, not a
/// cosmetic blend) — neither is affected by this setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ResamplingMethod {
    /// Nearest-neighbour: each output pixel takes the value of the single
    /// polar cell `(ray, bin)` it falls in. Cells tile the output plane and
    /// grow wider with range, so the discrete radar bins stay visible —
    /// sharp, with every gate's value preserved. **Default.**
    #[default]
    Nearest,
    /// Bilinear: blend the four surrounding `(ray, bin)` cells, smoothing the
    /// radial bin/wedge structure that becomes coarse far from the radar
    /// (#186). Mask-aware (renormalises over the valid neighbours, never
    /// blends across nodata/undetect). Smoother, but softens peaks and detail.
    Bilinear,
}

/// Configuration for the ODIM_H5 weather-radar engine
/// (`engine_type = "odim"`).
///
/// Phase 1 supports COMP (composite) reflectivity files from a local
/// directory or an S3-compatible bucket. STAC sources land in
/// Phase 2; PVOL polar-volume EDR trajectory queries land in Phase 3.
/// See [[project_odim_engine_plan]] for the full multi-phase roadmap.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct OdimConfig {
    /// Strftime filename template. ODIM files typically encode time
    /// in the filename (e.g. `"202503251200_radar_fi.h5"` or
    /// `"%Y%m%dT%H%M_polar_finland_anjalankoski.h5"`). Auto-derives
    /// the regex and timestamp format. Preferred over `filename_pattern`.
    /// The whole filename must match, so partial uploads never do.
    pub filename_template: Option<String>,
    /// Explicit regex with named `(?P<timestamp>…)` capture group, for
    /// filenames `filename_template` can't express. Requires
    /// `timestamp_format`. Used as written: without `^…$` anchors partial
    /// uploads may match.
    pub filename_pattern: Option<String>,
    /// chrono strftime format for parsing `filename_pattern`'s
    /// timestamp capture.
    pub timestamp_format: Option<String>,

    /// Parameter name advertised to clients (e.g. `"reflectivity"`).
    /// Required for single-parameter `engine_type = "odim"` (COMP)
    /// collections. Unused — and may be omitted — by the multi-parameter
    /// `engine_type = "odim-volume"` (PVOL) engine, which auto-expands into
    /// one collection per radar site whose parameters are the bare ODIM
    /// quantities (`DBZH`, `VRADH`, …) read from the volume files.
    pub parameter: Option<String>,
    /// Unit of measurement (e.g. `"dBZ"`). Pure metadata: the engine
    /// does not convert between units. Required for `engine_type = "odim"`;
    /// optional for `engine_type = "odim-volume"`.
    pub unit: Option<String>,

    /// Override nodata sentinel. Takes precedence over the file's
    /// `/dataset1/data1/what/nodata` attribute. Useful when a
    /// producer ships files with a missing or mis-declared nodata
    /// value.
    pub nodata: Option<f64>,
    /// Override gain factor. Takes precedence over `/dataset1/data1/
    /// what/gain` (or root-level `/what/gain` for producers that
    /// place it there). `physical = raw * gain + offset`.
    pub gain: Option<f64>,
    /// Override offset. Same precedence rules as `gain`.
    pub offset: Option<f64>,

    /// Directory poll interval in seconds. Default: 30.
    #[serde(default = "default_poll_interval")]
    pub poll_interval_secs: u64,
    /// Maximum number of files to keep in the catalog (most recent by
    /// timestamp). Default: unbounded. Useful for sources where the
    /// directory may hold years of history.
    pub max_files: Option<usize>,

    /// S3-compatible endpoint URL (e.g. `https://s3.waw3-1.cloudferro.com`).
    /// When `endpoint` + `bucket` are set the engine reads from S3.
    /// Otherwise the source is the collection's `data_path`: an
    /// `http(s)://` URL selects an HTTP(S) object store (COMP only — the
    /// directory must be WebDAV/`PROPFIND`-listable; a plain Apache/nginx
    /// autoindex is not), and any other value is a local directory.
    pub endpoint: Option<SourceUrl>,
    /// S3 bucket name. Required when `endpoint` is set.
    pub bucket: Option<String>,
    /// Object key prefix, optionally carrying strftime templates
    /// (e.g. `%Y/%m/%d/OPERA/COMP/`). Expanded per UTC date on every
    /// poll so the scan stays current across day boundaries. For an
    /// `http(s)://` `data_path` (COMP) it is appended under the URL path.
    pub prefix_pattern: Option<String>,
    /// ISO 8601 duration bounding which timesteps to keep, relative to
    /// now (e.g. `-PT12H` for the last 12 hours). For S3/HTTP sources it
    /// drives both prefix date expansion and timestamp filtering; for a
    /// local `data_path` (COMP and PVOL) it bounds which files are
    /// retained from the directory on every scan (#465 — previously
    /// silently ignored for local sources). When unset, a remote scan
    /// falls back to a fixed recent-days window and a local scan keeps
    /// everything (bound retention with `max_files` or this field).
    pub time_window: Option<String>,
    /// Discovery mode for an `http(s)://` `data_path` source (COMP only;
    /// ignored for local and S3 sources):
    /// - `"list"` (default) — enumerate the directory with WebDAV
    ///   `PROPFIND`. Works for listable HTTP stores (#286).
    /// - `"template"` — don't list; instead build candidate filenames
    ///   from `filename_template` + `cadence_secs` walking back from now,
    ///   and probe them with `HEAD`. For non-listable autoindex servers
    ///   such as DWD opendata (#287). Requires `filename_template`.
    pub discovery: Option<String>,
    /// Probe cadence in seconds for `discovery = "template"` — the spacing
    /// of candidate timestamps (e.g. `300` for a 5-minute radar feed).
    /// Required in template mode; ignored otherwise.
    pub cadence_secs: Option<u64>,

    /// Resampling method for the PVOL (`engine_type = "odim-volume"`)
    /// Cartesian render (WMS/Maps/Tiles). Default `nearest` — the discrete
    /// radar bins stay visible with full detail; set `bilinear` to smooth the
    /// radial bin structure that gets coarse far from the radar (#186). Only
    /// the per-site PVOL map render reads this; the COMP composite render and
    /// every EDR query are nearest regardless. See [`ResamplingMethod`].
    #[serde(default)]
    pub resampling: ResamplingMethod,

    /// Number of the lowest elevation sweeps whose pixel arrays are
    /// **pre-decoded into the pixel cache at poll time** (`engine_type =
    /// "odim-volume"`, remote **and** local sources — #461/#472).
    ///
    /// The poll loop already holds each new volume's full bytes to build the
    /// catalog; pre-warming decodes the base tilt(s) straight from those bytes
    /// (on the background runtime) so the **first** interactive WMS/Maps/Tiles
    /// render of a freshly-advertised timestep is a cache hit instead of a cold
    /// whole-`.h5` read on a render-semaphore permit — the cause of dropped
    /// frames on remote sources (#461) and of off-peak p99 spikes on local
    /// ones, whose page cache is reclaimed between renders (#472). Default `1`
    /// (the lowest sweep — the standard base-reflectivity animation view).
    /// Only the volume's default quantity (`DBZH`, else `TH`, else the first)
    /// is warmed, the one an unqualified layer renders; other quantities read
    /// on first use (#992). Set higher to warm more tilts, `0` to disable.
    /// Bounded by the pixel-cache byte budget (`MC_PVOL_PIXEL_CACHE_MB`), half
    /// of which holds pre-warmed entries until they are read.
    #[serde(default = "default_prewarm_sweeps")]
    pub prewarm_sweeps: usize,

    /// The quantities whose lowest `prewarm_sweeps` sweeps each poll
    /// pre-decodes (`engine_type = "odim-volume"`, #1046), e.g. `["DBZH",
    /// "VRADH"]` for clients that animate Doppler velocity as well. Unset:
    /// the volume's default quantity only (`DBZH`, else `TH`, else the
    /// first), the one an unqualified layer renders (#992). A quantity a
    /// volume lacks is skipped; an empty list warms nothing; an empty name is
    /// a load error. Each quantity warmed adds its sweeps to the pre-warm
    /// working set: size `MC_PVOL_PIXEL_CACHE_MB` to about twice sites ×
    /// retained volumes × `prewarm_sweeps` × quantities × one sweep (#476).
    #[serde(default)]
    pub prewarm_quantities: Option<Vec<String>>,

    /// Most radar sites one PVOL source (`engine_type = "odim-volume"`)
    /// registers, each a collection of its own (#1619). A site past it is
    /// left out with a rate-limited WARN, so a producer writing a changing or
    /// garbled `NOD` cannot add collections without end. A registered site
    /// keeps its place while its volumes are gone, until a reload or
    /// `forget_sites_after` drops its collection. Default `256`, well above
    /// a national network; `0` is a load error.
    #[serde(default = "default_max_sites")]
    pub max_sites: usize,

    /// Where a PVOL source's layout names the radar (`engine_type =
    /// "odim-volume"`, #1619): the last `/`-separated segments of an object
    /// key or path, with `{nod}` exactly once and `*` for any other text
    /// inside a segment. `"{nod}/*/*"` reads the folder two levels above the
    /// file, `"*_{nod}_PVOL.h5"` its name. A volume whose `NOD` is not the one
    /// its key names there, ASCII case aside, is skipped with a WARN: set it
    /// for a source spanning several producers, so one's file cannot appear
    /// under another's radar. Unset: the `NOD` comes from the file alone.
    #[serde(default)]
    pub nod_key_pattern: Option<String>,

    /// How long a registered radar site of a PVOL source (`engine_type =
    /// "odim-volume"`) may be absent from its catalog before the server drops
    /// its collection without a reload (#1619): an ISO 8601 duration of at
    /// least a day, such as `"P7D"`; a shorter one is a load error. Only time
    /// in which the source goes on delivering other radars' volumes counts,
    /// so an outage of the whole source, or a prefix that fails to list,
    /// drops nothing. A site that comes back is registered again. Set it
    /// longer than the longest outage of one radar: past it the site's URLs
    /// are 404 instead of empty maps. Unset: a site stays until a reload.
    #[serde(default)]
    pub forget_sites_after: Option<String>,
}

/// Default [`OdimConfig::max_sites`]. Exposed so the COMP engine, which
/// ignores the setting, can tell it was set.
pub const DEFAULT_MAX_SITES: usize = 256;

fn default_max_sites() -> usize {
    DEFAULT_MAX_SITES
}

/// Default lowest-sweep pre-warm depth: the base tilt (the common animation
/// view). See [`OdimConfig::prewarm_sweeps`]. Exposed so engines can compare a
/// configured value against the default (e.g. to warn when it is set on a
/// collection type that ignores it) without re-hardcoding the magic number.
pub const DEFAULT_PREWARM_SWEEPS: usize = 1;

fn default_prewarm_sweeps() -> usize {
    DEFAULT_PREWARM_SWEEPS
}

fn default_grib_poll_interval() -> u64 {
    // 10 minutes. NWP models typically publish a new run every 6 h (some less
    // often), with steps trickling in over ~1-2 h, so frequent polling mostly
    // re-lists unchanged runs. Override per collection via `poll_interval_secs`
    // for the rare model that updates more often.
    600
}

/// Default `[grib] grid_cache_mb`.
pub const DEFAULT_GRID_CACHE_MB: u64 = 256;

/// Default `[grib] point_index_cache_mb` without a message cache, and the
/// floor of the size derived from one ([`GribConfig::effective_point_index_cache_mb`]).
pub const DEFAULT_POINT_INDEX_CACHE_MB: u64 = 16;

/// The share of `[grib] message_cache_mb`, in percent, an unset
/// `point_index_cache_mb` takes (#1333). Over 48 real GFS 0.25° template
/// 5.3 messages an index was 13–20 % of a TMP message and 20–23 % of a
/// PRATE one, 18 % on average. The index is mostly group descriptors, so it
/// barely shrinks with the message. 25 % covers the largest, so the GFS
/// indexes stay resident with the messages the message cache holds; a
/// CCSDS source, at 1–6 KB an index, fills only a small part of it.
const POINT_INDEX_SHARE_OF_MESSAGE_CACHE_PERCENT: u64 = 25;

/// Default `[grib] read_ahead`: the steps a map render reads ahead (#1335).
/// A client waiting on each frame asks for the next once this one is drawn,
/// while that step's GET, started when this frame's message was read, may
/// still be in flight: the render is only a part of a GET (0.25–1 s, more
/// with a bucket's 503 retries). Three steps give the step after it two
/// frames' head start; a client keeping four requests in flight hides the
/// rest itself.
pub const DEFAULT_GRIB_READ_AHEAD: usize = 3;

/// The deepest `[grib] read_ahead`. Past a dozen steps a frame reads much
/// of its run ahead, the pre-warm's job: every frame then spends its share
/// on steps a client may never draw.
pub const MAX_GRIB_READ_AHEAD: usize = 12;

/// The run hours of `[grib] run_hours` unset.
const DEFAULT_GRIB_RUN_HOURS: &[u32] = &[0, 6, 12, 18];

/// The longest step `[grib] expected_steps` may name, in hours: 100 years,
/// the longest engine-grib's index parsers accept.
const MAX_EXPECTED_STEP_HOURS: u32 = 100 * 366 * 24;

/// The most steps `[grib] expected_steps` may name for one run hour: over a
/// year of hourly ones.
const MAX_EXPECTED_STEPS: usize = 10_000;

/// `text` as a number written in digits only.
fn parse_digits(text: &str) -> Option<u32> {
    text.bytes()
        .all(|byte| byte.is_ascii_digit())
        .then(|| text.parse().ok())
        .flatten()
}

/// The hours of one run hour's `[grib] expected_steps`: a comma-separated
/// list of single hours and `first/last/every` ranges, both ends included.
fn parse_step_schedule(text: &str) -> Result<BTreeSet<u32>, String> {
    let mut steps = BTreeSet::new();
    for item in text.split(',').map(str::trim) {
        let numbers: Option<Vec<u32>> = item.split('/').map(parse_digits).collect();
        let (first, last, every) = match numbers.as_deref() {
            Some(&[step]) => (step, step, 1),
            Some(&[first, last, every]) => (first, last, every),
            _ => {
                return Err(format!(
                    "'{item}' is neither an hour nor a 'first/last/every' range of hours"
                ))
            }
        };
        if last > MAX_EXPECTED_STEP_HOURS {
            return Err(format!(
                "'{item}' is past the longest step, {MAX_EXPECTED_STEP_HOURS} hours"
            ));
        }
        if first > last || every == 0 || !(last - first).is_multiple_of(every) {
            return Err(format!("the range '{item}' does not end on its last step"));
        }
        if ((last - first) / every) as usize >= MAX_EXPECTED_STEPS {
            return Err(format!("'{item}' is more than {MAX_EXPECTED_STEPS} steps"));
        }
        steps.extend((first..=last).step_by(every as usize));
    }
    Ok(steps)
}

fn default_grib_read_ahead() -> usize {
    DEFAULT_GRIB_READ_AHEAD
}

/// Mutually exclusive GRIB collection families. A single-level collection
/// carries fixed-height products as parameters, without a vertical axis.
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[serde(rename_all = "lowercase")]
pub enum GribLevelType {
    Single,
    Pressure,
    Model,
}

impl GribLevelType {
    pub fn suffix(self) -> &'static str {
        match self {
            Self::Single => "single",
            Self::Pressure => "pressure",
            Self::Model => "model",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Single => "Single level",
            Self::Pressure => "Pressure levels",
            Self::Model => "Model / hybrid levels",
        }
    }
}

/// An Azure Blob container read with a shared access signature (SAS) token
/// from a public token endpoint (#1560), such as the Planetary Computer
/// mirror of ECMWF's open data. The endpoint issues short-lived tokens
/// without credentials; ds-storage fetches and renews them, so no secret is
/// ever configured here.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AzureSourceConfig {
    /// Storage account, e.g. "ai4edataeuwest".
    pub account: String,
    /// Blob container in the account, e.g. "ecmwf".
    pub container: String,
    /// URL a GET of which answers a SAS token for the container, as
    /// `{"token": "…", "msft:expiry": "…"}`, e.g.
    /// "https://planetarycomputer.microsoft.com/api/sas/v1/token/ai4edataeuwest/ecmwf".
    pub token_url: SourceUrl,
    /// Blob service URL. Default: `https://{account}.blob.core.windows.net`.
    /// Set it for a sovereign cloud or an emulator.
    pub endpoint: Option<SourceUrl>,
}

impl AzureSourceConfig {
    /// The blob service URL, without a trailing `/`.
    pub fn blob_endpoint(&self) -> String {
        match &self.endpoint {
            Some(endpoint) => endpoint.trim_end_matches('/').to_string(),
            None => format!("https://{}.blob.core.windows.net", self.account),
        }
    }

    /// Why this source cannot be read, if so. The names are Azure's, so
    /// they can stand in a URL. Both URLs must be https, since the token
    /// travels in them; http is allowed to a loopback address only, for an
    /// emulator. Neither may carry credentials or a query.
    pub fn check(&self) -> Result<(), String> {
        let lower_alnum = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
        if !(3..=24).contains(&self.account.len()) || !self.account.chars().all(lower_alnum) {
            return Err(format!(
                "account '{}' must be 3 to 24 lowercase letters and digits",
                self.account
            ));
        }
        let name = &self.container;
        if !(3..=63).contains(&name.len())
            || !name.chars().all(|c| lower_alnum(c) || c == '-')
            || name.starts_with('-')
            || name.ends_with('-')
            || name.contains("--")
        {
            return Err(format!(
                "container '{name}' must be 3 to 63 lowercase letters, digits and single hyphens"
            ));
        }
        check_secret_bearing_url("token_url", &self.token_url)?;
        if let Some(endpoint) = &self.endpoint {
            check_secret_bearing_url("endpoint", endpoint)?;
        }
        Ok(())
    }
}

/// A second source of the files a remote GRIB source serves, under the same
/// keys, `[grib.fallback]` (#1560): S3 `endpoint`+`bucket` or an Azure
/// container. It is read while the first throttles or cannot be reached.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct GribFallbackConfig {
    /// S3-compatible endpoint URL.
    pub endpoint: Option<SourceUrl>,
    /// S3 bucket name.
    pub bucket: Option<String>,
    /// Azure Blob container, `[grib.fallback.azure]`.
    pub azure: Option<AzureSourceConfig>,
}

impl GribFallbackConfig {
    /// Why this source cannot be read, if so.
    fn check(&self) -> Result<(), String> {
        match (&self.endpoint, &self.bucket, &self.azure) {
            (Some(_), Some(_), None) => Ok(()),
            (None, None, Some(azure)) => azure.check(),
            _ => Err("requires either 'endpoint' and 'bucket' or [grib.fallback.azure]".into()),
        }
    }
}

/// The host in `rest`, a URL past its `://`: without credentials, port or an
/// IPv6 address's brackets.
fn url_host(rest: &str) -> &str {
    let authority = rest.split(['/', '\\', '?', '#']).next().unwrap_or_default();
    let host = authority.rsplit('@').next().unwrap_or_default();
    match host.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or_default(),
        None => host.split(':').next().unwrap_or_default(),
    }
}

/// Whether `host` is this machine: nothing sent to it is on a network.
fn is_loopback(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

/// Why `url`, the setting `key`, may not be sent or answer a secret: not
/// https (http to a loopback address excepted), no host, or credentials, a
/// query or a fragment in it. The message names the key only: a rejected
/// URL may hold a secret.
fn check_secret_bearing_url(key: &str, url: &str) -> Result<(), String> {
    let lower = url.to_ascii_lowercase();
    let (rest, https) = match (
        lower.strip_prefix("https://"),
        lower.strip_prefix("http://"),
    ) {
        (Some(rest), _) => (rest, true),
        (None, Some(rest)) => (rest, false),
        (None, None) => return Err(format!("{key} must be an https:// URL")),
    };
    if url.contains(['?', '#', '\\']) || url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(format!(
            "{key} must have no query, fragment, backslash or whitespace"
        ));
    }
    let authority = rest.split('/').next().unwrap_or_default();
    if authority.contains('@') {
        return Err(format!("{key} must carry no credentials"));
    }
    let host = url_host(rest);
    if host.is_empty() {
        return Err(format!("{key} must name a host"));
    }
    if !https && !is_loopback(host) {
        return Err(format!(
            "{key} must be an https:// URL (http:// only to a loopback address)"
        ));
    }
    Ok(())
}

/// A source whose files are found by name, `[grib.files]`: one GRIB2
/// message per file, one file per parameter (and level) and forecast step,
/// without index files. `data_path` is its base and `run_hours` its runs.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct GribFilesConfig {
    /// Directories below `data_path`, as a template: strftime codes of the
    /// run's date, `{run}` its hour, `{lead:3}` the step in hours in so many
    /// digits, 1 to 4, and `{parameter}` a parameter's `file`.
    #[serde(default)]
    pub prefix_pattern: String,
    /// The filename, a template as `prefix_pattern`.
    pub filename_template: String,
    /// The steps published, in hours: a comma-separated list of hours or
    /// `first/last/every` ranges, `"0/78/1,81/120/3"`.
    pub leads: Option<String>,
    /// How far back runs are looked for (ISO 8601 duration). Default:
    /// [`Self::DEFAULT_RUN_WINDOW`].
    pub run_window: Option<String>,
    /// A file unmodified this long is whole (ISO 8601 duration). Default:
    /// 10 minutes. A newer one is once two polls find it unchanged.
    pub min_age: Option<String>,
    /// How long after its first file a run is served without the files
    /// still missing (ISO 8601 duration). Default: 30 minutes. Set it past
    /// the time the producer takes to upload a run.
    pub run_grace: Option<String>,
    /// Read the server's directory listings, one request per directory,
    /// where it has them (Apache and nginx auto-index pages). Default: true.
    /// `false`, or a server without them: one HEAD per file.
    #[serde(default = "default_true")]
    pub listings: bool,
    /// The parameters served; nothing else on the server is looked for.
    pub parameters: Vec<GribFilesParameter>,
    /// Where the cells of an unstructured grid (GRIB2 template 3.101) are,
    /// `[grib.files.mesh]`. Required for fields on one.
    pub mesh: Option<GribFilesMesh>,
}

/// The files holding an unstructured grid's cell centres, and the regular
/// grid its fields are served on.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct GribFilesMesh {
    /// What `{parameter}` stands for in the names of the two files, each a
    /// field in degrees on the same grid.
    pub longitude: String,
    pub latitude: String,
    /// The step of a run they are published at. Default: 0.
    #[serde(default)]
    pub lead: u32,
    /// The spacing in degrees of the regular grid the cells are
    /// interpolated onto, near the cells' own.
    pub step: f64,
}

/// One entry of `[[grib.files.parameters]]`.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct GribFilesParameter {
    /// What `{parameter}` stands for in its files' names, which may span
    /// directories. With `levels`, `{level}` in it is a level, `{level:4}`
    /// one of four digits.
    pub file: String,
    /// The name it is served under. Default: `file`.
    pub name: Option<String>,
    /// The levels it has a file each of, as the names spell them. The level
    /// served is the one each message states.
    pub levels: Option<Vec<u32>>,
    /// Its steps where they differ from `[grib.files] leads`: an
    /// accumulation may have none at 0.
    pub leads: Option<String>,
}

/// One file name part of [`GribFilesConfig::expanded`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GribFilesToken {
    /// What `{parameter}` stands for.
    pub token: String,
    /// The name its field is served under.
    pub name: String,
    /// Its steps in hours, ascending.
    pub leads: Vec<u32>,
}

impl GribFilesConfig {
    pub const DEFAULT_RUN_WINDOW: &'static str = "P2D";

    /// Every parameter and level listed, in order; `Err` says what is wrong
    /// with one.
    pub fn expanded(&self) -> Result<Vec<GribFilesToken>, String> {
        let mut tokens = Vec::new();
        for parameter in &self.parameters {
            let GribFilesParameter { file, name, .. } = parameter;
            let name = name.as_ref().unwrap_or(file);
            if name.trim().is_empty() || name.contains(['{', '}']) {
                return Err(format!("parameter '{file}' needs a 'name'"));
            }
            let leads = parameter.leads.as_ref().or(self.leads.as_ref());
            let leads = leads
                .ok_or_else(|| format!("parameter '{file}' has no 'leads', nor has the table"))?;
            let leads: Vec<u32> = parse_step_schedule(leads)
                .map_err(|why| format!("leads of '{file}': {why}"))?
                .into_iter()
                .collect();
            let at_level = |level: u32| {
                let mut token = file.replace("{level}", &level.to_string());
                for width in 1..=6 {
                    token =
                        token.replace(&format!("{{level:{width}}}"), &format!("{level:0width$}"));
                }
                token
            };
            let files = match &parameter.levels {
                None => vec![file.clone()],
                Some(levels) if levels.is_empty() => {
                    return Err(format!("parameter '{file}' lists no level in 'levels'"))
                }
                Some(levels) => levels.iter().map(|&level| at_level(level)).collect(),
            };
            for token in files {
                if token.contains(['{', '}']) || (parameter.levels.is_some() && token == *file) {
                    return Err(format!(
                        "parameter '{file}' names {{level}} or {{level:N}}, N of 1 to 6 digits, \
                         exactly when it lists 'levels'"
                    ));
                }
                tokens.push(GribFilesToken {
                    token,
                    name: name.clone(),
                    leads: leads.clone(),
                });
            }
        }
        if tokens.is_empty() {
            return Err("lists no 'parameters'".into());
        }
        Ok(tokens)
    }
}

/// The WIS2 notifications announcing the files of `[grib.files]`,
/// `[grib.wis2]` (#1765). The subscription is [`Wis2Config`]'s; a table of
/// its own, since a notification's file is never downloaded whole here and
/// an unknown key is an error.
#[derive(Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct GribWis2Config {
    #[serde(default = "default_wis2_broker")]
    pub broker: SourceUrl,
    #[serde(default = "default_wis2_username")]
    pub username: String,
    #[serde(default = "default_wis2_password")]
    pub password: String,
    #[serde(default, deserialize_with = "de_trimmed_opt_string")]
    pub password_env: Option<String>,
    pub topics: Vec<String>,
    #[serde(default, deserialize_with = "de_trimmed_opt_string")]
    pub client_id_prefix: Option<String>,
    #[serde(default = "default_wis2_session_expiry_secs")]
    pub session_expiry_secs: u32,
    #[serde(default = "default_wis2_keep_alive_secs")]
    pub keep_alive_secs: u64,
    #[serde(default = "default_wis2_dedup_window")]
    pub dedup_window: String,
    #[serde(default = "default_wis2_degrade_after_secs")]
    pub degrade_after_secs: u64,
    /// The other URLs of `data_path`'s directory, each `https://…/`: what
    /// the notifications' links begin with where that is not `data_path`.
    /// A link beginning with neither is ignored. The file is read below
    /// `data_path` whatever its link says.
    #[serde(default)]
    pub download_allowlist: Vec<SourceUrl>,
    /// How long without a notification of one of the source's files before
    /// the collection is reported `degraded` (ISO 8601 duration). Default:
    /// [`Self::DEFAULT_STALE_AFTER`]. Set it past the longest pause between
    /// two runs' uploads.
    pub stale_after: Option<String>,
}

/// As [`Wis2Config`]'s: no password (#1609).
impl std::fmt::Debug for GribWis2Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GribWis2Config")
            .field("subscription", &self.subscription())
            .field("stale_after", &self.stale_after)
            .finish()
    }
}

impl GribWis2Config {
    pub const DEFAULT_STALE_AFTER: &'static str = "PT24H";

    /// The subscription, for the client in `ds-wis2`.
    pub fn subscription(&self) -> Wis2Config {
        Wis2Config {
            broker: self.broker.clone(),
            username: self.username.clone(),
            password: self.password.clone(),
            password_env: self.password_env.clone(),
            topics: self.topics.clone(),
            client_id_prefix: self.client_id_prefix.clone(),
            session_expiry_secs: self.session_expiry_secs,
            keep_alive_secs: self.keep_alive_secs,
            download_allowlist: self.download_allowlist.clone(),
            dedup_window: self.dedup_window.clone(),
            degrade_after_secs: self.degrade_after_secs,
            ..Wis2Config::default()
        }
    }

    /// `stale_after` parsed; an error once validation has passed it is
    /// impossible.
    pub fn stale_after(&self) -> Result<chrono::Duration, crate::error::DataServerError> {
        let value = self.stale_after.as_deref();
        crate::datetime::parse_iso8601_duration(value.unwrap_or(Self::DEFAULT_STALE_AFTER))
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct GribConfig {
    /// Files found by name instead of by index files, `[grib.files]`.
    /// Needs `data_path` and `max_runs`.
    #[serde(default)]
    pub files: Option<GribFilesConfig>,
    /// Notifications of the files of `[grib.files]`, `[grib.wis2]`: a step
    /// is served as soon as its files are announced.
    #[serde(default)]
    pub wis2: Option<GribWis2Config>,
    /// Expand this source into `{id}-single`, `{id}-pressure`, and/or
    /// `{id}-model`, only for enabled families present in the indexes.
    /// Omitted preserves the existing collection ID and canonical-level view.
    pub level_types: Option<Vec<GribLevelType>>,
    /// Local directory of `.grib2` + index sidecar files. Mutually exclusive
    /// with `endpoint`/`bucket` (S3). When set, the engine lists this directory
    /// directly for index files — `prefix_pattern`'s strftime/run-hour
    /// templating does not apply (it is used, if present, as a literal
    /// sub-prefix; default = the directory root). A remote URL
    /// (`s3://`/`http(s)://`) is also accepted here as a fixed-prefix source.
    pub data_path: Option<SourceUrl>,
    /// S3-compatible endpoint URL, e.g. "https://s3.amazonaws.com"
    pub endpoint: Option<SourceUrl>,
    /// S3 bucket name. Required when endpoint is set.
    pub bucket: Option<String>,
    /// Azure Blob container, `[grib.azure]` (#1560), in place of
    /// `endpoint`+`bucket`: the same keys below the same `prefix_pattern`.
    #[serde(default)]
    pub azure: Option<AzureSourceConfig>,
    /// A second remote source of the same files (#1560), read while the
    /// first, `endpoint`+`bucket` or `azure`, throttles or cannot be reached.
    #[serde(default)]
    pub fallback: Option<GribFallbackConfig>,
    /// Prefix pattern with strftime templates, e.g. "%Y%m%d/00z/ifs/0p25/oper/".
    /// Required for a remote (`endpoint`+`bucket`, `azure`) source. Optional for a
    /// local `data_path`, where it is used (if present) as a *literal*
    /// sub-prefix under the directory — no strftime/date templating; default
    /// "" = the directory root.
    pub prefix_pattern: Option<String>,
    /// Suffix for index files. Default: ".index"
    pub index_suffix: Option<String>,
    /// Suffix for GRIB data files. Default: ".grib2"
    pub data_suffix: Option<String>,
    /// Poll interval in seconds. Default: 600 (10 min)
    #[serde(default = "default_grib_poll_interval")]
    pub poll_interval_secs: u64,
    /// The newest forecast runs to retain that have finished publishing;
    /// the newest run is kept on top of them while it publishes (#1562).
    /// Unset keeps every run found.
    pub max_runs: Option<usize>,
    /// The forecast steps the producer publishes, by run hour (#1569): two
    /// digits to a comma-separated list of hours or `first/last/every`
    /// ranges, `"00" = "0/144/3,150/360/6"`. The newest run of a listed hour
    /// has finished publishing once each of its steps has been read, without
    /// the 30-minute grace; a run hour not listed keeps the grace. Needs
    /// `max_runs`. Parsed by [`Self::expected_step_hours`].
    #[serde(default)]
    pub expected_steps: Option<BTreeMap<String, String>>,
    /// Time window for file selection (ISO 8601 duration)
    pub time_window: Option<String>,
    /// Optional parameter filter — only expose these params. Default: all.
    pub parameters: Option<Vec<String>>,
    /// Grid cache size in MB. Unset: [`DEFAULT_GRID_CACHE_MB`]. Like every
    /// size key, `{ min, max }` leaves it to the memory plan within those
    /// bounds (#1313). The size is [`Self::effective_grid_cache_mb`].
    #[serde(default)]
    pub grid_cache_mb: Option<CacheSize>,
    /// Compressed GRIB message cache in MiB, separate from decoded grids.
    /// Unset: 0 (disabled). Shared by every level collection of this
    /// source. The size is [`Self::effective_message_cache_mb`].
    #[serde(default)]
    pub message_cache_mb: Option<CacheSize>,
    /// Point-index cache in MiB, one shard: position queries on CCSDS
    /// (5.42, #1300) and complex-packed (5.3, #1302) fields decode only the
    /// blocks or rows their points need. Unset: 25 % of `message_cache_mb`,
    /// never below 16, so the indexes stay resident with the messages kept
    /// (#1333); 16 without a message cache. A value set here, `0` included,
    /// is the size; a range clamps the derived size. `0` disables that
    /// path; every field is decoded in full.
    /// The size is [`Self::effective_point_index_cache_mb`].
    #[serde(default)]
    pub point_index_cache_mb: Option<CacheSize>,
    /// Pre-warm, as the poll catalogues new steps of the newest run, the
    /// messages of the parameters and levels EDR position queries read in
    /// the last 24 hours (#1335), within a quarter of `message_cache_mb`
    /// per run. Default: `true`; nothing happens without a message cache or
    /// a recent read. `false` turns it off for this source.
    #[serde(default = "default_true")]
    pub prewarm: bool,
    /// Read ahead of map animations (#1335): after a WMS, Maps or Tiles
    /// render draws a step of a parameter, fetch the messages it would draw
    /// at that run's next `read_ahead` steps into the message cache, within
    /// a quarter of `message_cache_mb` per run, two GETs at a time together
    /// with the pre-warm. Default: [`DEFAULT_GRIB_READ_AHEAD`], at most
    /// [`MAX_GRIB_READ_AHEAD`]; nothing without a message cache. `0` turns
    /// it off for this source.
    #[serde(default = "default_grib_read_ahead")]
    pub read_ahead: usize,
    /// Model run hours to poll. Default: all (00, 06, 12, 18)
    pub run_hours: Option<Vec<u32>>,
    /// Index file format: "ecmwf-json" (default) or "wgrib2".
    /// ECMWF open data ships JSON-lines index files; NOAA GFS ships
    /// wgrib2 colon-separated text index files.
    pub index_format: Option<String>,
    /// Optional substring that every matching index filename must contain.
    /// Used to narrow down S3 listings when the directory holds multiple
    /// product variants sharing the index suffix. For example, GFS atmos
    /// directories contain pgrb2.0p25, pgrb2.0p50, pgrb2b, goessimpgrb2,
    /// etc. — all ending in `.idx`. Set `filename_contains = "pgrb2.0p25"`
    /// to keep only the 0.25-degree forecast files.
    pub filename_contains: Option<String>,
}

impl GribConfig {
    /// Defaults for an auto-discovered local directory of GRIB2 + index
    /// sidecars (#411). `data_path` is the directory; the index/data suffixes
    /// and index format come from what was found on disk.
    pub fn auto_local(
        data_path: String,
        index_suffix: String,
        data_suffix: String,
        index_format: Option<String>,
    ) -> Self {
        GribConfig {
            files: None,
            wis2: None,
            level_types: None,
            data_path: Some(data_path.into()),
            endpoint: None,
            bucket: None,
            azure: None,
            fallback: None,
            prefix_pattern: None,
            index_suffix: Some(index_suffix),
            data_suffix: Some(data_suffix),
            poll_interval_secs: default_grib_poll_interval(),
            max_runs: None,
            expected_steps: None,
            time_window: None,
            parameters: None,
            grid_cache_mb: None,
            message_cache_mb: None,
            point_index_cache_mb: None,
            prewarm: true,
            read_ahead: DEFAULT_GRIB_READ_AHEAD,
            run_hours: None,
            index_format,
            filename_contains: None,
        }
    }

    /// The ids of the collections a source `id` is served as: its own, or
    /// one per level family.
    pub fn collection_ids(&self, id: &str) -> Vec<String> {
        match &self.level_types {
            None => vec![id.to_owned()],
            Some(types) => types
                .iter()
                .map(|family| format!("{id}-{}", family.suffix()))
                .collect(),
        }
    }

    /// Why `[grib.files]` cannot be served as configured, if so.
    fn check_files(&self, files: &GribFilesConfig) -> Result<(), String> {
        files.expanded()?;
        if self.data_path.is_none() {
            return Err("needs 'data_path', the URL or directory its files are below".into());
        }
        if self.max_runs.is_none_or(|runs| runs == 0) {
            return Err("needs 'max_runs', at least 1: each run kept is looked up by name".into());
        }
        let index_settings = [
            ("endpoint", self.endpoint.is_some()),
            ("bucket", self.bucket.is_some()),
            ("azure", self.azure.is_some()),
            ("fallback", self.fallback.is_some()),
            ("prefix_pattern", self.prefix_pattern.is_some()),
            ("index_suffix", self.index_suffix.is_some()),
            ("data_suffix", self.data_suffix.is_some()),
            ("index_format", self.index_format.is_some()),
            ("filename_contains", self.filename_contains.is_some()),
            ("expected_steps", self.expected_steps.is_some()),
            ("parameters", self.parameters.is_some()),
        ];
        if let Some((key, _)) = index_settings.iter().find(|(_, set)| *set) {
            return Err(format!(
                "does not go with [grib] '{key}', of an indexed source"
            ));
        }
        if let Some(mesh) = &files.mesh {
            if !(mesh.step > 0.0 && mesh.step <= 10.0) {
                return Err(format!("mesh.step of {} degrees", mesh.step));
            }
        }
        for (key, value) in [
            ("run_window", &files.run_window),
            ("min_age", &files.min_age),
            ("run_grace", &files.run_grace),
        ] {
            if let Some(value) = value {
                crate::datetime::parse_iso8601_duration(value)
                    .map_err(|e| format!("{key} '{value}': {e}"))?;
            }
        }
        Ok(())
    }

    /// Why `[grib.wis2]` cannot be served as configured, if so.
    fn check_wis2(
        &self,
        id: &str,
        wis2: &GribWis2Config,
    ) -> Result<(), crate::error::DataServerError> {
        let invalid = |why: String| {
            crate::error::DataServerError::Config(format!("Collection '{id}': [grib.wis2]{why}"))
        };
        if self.files.is_none() {
            return Err(invalid(
                " announces the files of a [grib.files] table, and there is none".into(),
            ));
        }
        validate_wis2(id, "grib.wis2", &wis2.subscription())?;
        wis2.stale_after()
            .map_err(|e| invalid(format!(".stale_after: {e}")))?;
        let data_path = self.data_path.as_deref().unwrap_or_default();
        let lower = data_path.to_ascii_lowercase();
        let http = lower.starts_with("http://") || lower.starts_with("https://");
        if !http && wis2.download_allowlist.is_empty() {
            return Err(invalid(
                " needs 'download_allowlist': no link begins with a 'data_path' that is not \
                 an http(s) URL"
                    .into(),
            ));
        }
        Ok(())
    }

    /// The run hours substituted into a remote `prefix_pattern`'s `{run}`.
    pub fn effective_run_hours(&self) -> &[u32] {
        self.run_hours.as_deref().unwrap_or(DEFAULT_GRIB_RUN_HOURS)
    }

    /// `expected_steps` as hours by run hour, empty when unset; `Err` says
    /// what is wrong with it.
    pub fn expected_step_hours(&self) -> Result<BTreeMap<u32, BTreeSet<u32>>, String> {
        let Some(schedule) = &self.expected_steps else {
            return Ok(BTreeMap::new());
        };
        if schedule.is_empty() {
            return Err("names no run hour".into());
        }
        if self.max_runs.is_none() {
            return Err("needs 'max_runs': without it no run is evicted".into());
        }
        // A day's prefix, or a fixed one, may hold any run hour.
        let scanned = self
            .prefix_pattern
            .as_deref()
            .filter(|pattern| self.data_path.is_none() && pattern.contains("{run}"))
            .map(|_| self.effective_run_hours());
        let mut hours = BTreeMap::new();
        for (run, steps) in schedule {
            let hour = parse_digits(run)
                .filter(|&hour| run.len() == 2 && hour < 24)
                .ok_or_else(|| format!("'{run}' is not a run hour, \"00\" to \"23\""))?;
            if scanned.is_some_and(|scanned| !scanned.contains(&hour)) {
                return Err(format!("run hour '{run}' is not one of 'run_hours'"));
            }
            let steps =
                parse_step_schedule(steps).map_err(|why| format!("of run hour '{run}': {why}"))?;
            hours.insert(hour, steps);
        }
        Ok(hours)
    }

    /// The decoded-grid cache size in MiB: [`DEFAULT_GRID_CACHE_MB`] when
    /// `grid_cache_mb` is unset, a range's clamped into it.
    pub fn effective_grid_cache_mb(&self) -> u64 {
        resolve_cache_size(self.grid_cache_mb, DEFAULT_GRID_CACHE_MB)
    }

    /// The compressed-message cache size in MiB: 0 when `message_cache_mb`
    /// is unset, a range's minimum.
    pub fn effective_message_cache_mb(&self) -> u64 {
        resolve_cache_size(self.message_cache_mb, 0)
    }

    /// The point-index cache size in MiB: `point_index_cache_mb` when set,
    /// else 25 % of `message_cache_mb`, never below
    /// [`DEFAULT_POINT_INDEX_CACHE_MB`] (#1333); a range clamps that.
    pub fn effective_point_index_cache_mb(&self) -> u64 {
        resolve_cache_size(
            self.point_index_cache_mb,
            self.derived_point_index_cache_mb(),
        )
    }

    /// The point-index cache size an unset `point_index_cache_mb` takes:
    /// 25 % of the message cache, never below
    /// [`DEFAULT_POINT_INDEX_CACHE_MB`].
    pub fn derived_point_index_cache_mb(&self) -> u64 {
        (self
            .effective_message_cache_mb()
            .saturating_mul(POINT_INDEX_SHARE_OF_MESSAGE_CACHE_PERCENT)
            / 100)
            .max(DEFAULT_POINT_INDEX_CACHE_MB)
    }
}

fn default_zarr_poll_interval() -> u64 {
    300
}

/// Default `[zarr] cache_mb` and `[zarr.icechunk] decoded_cache_mb`.
pub const DEFAULT_ZARR_CACHE_MB: u64 = 256;

impl IcechunkConfig {
    /// The decoded-chunk cache size in MiB: [`DEFAULT_ZARR_CACHE_MB`] when
    /// `decoded_cache_mb` is unset, a range's clamped into it.
    pub fn effective_decoded_cache_mb(&self) -> u64 {
        resolve_cache_size(self.decoded_cache_mb, DEFAULT_ZARR_CACHE_MB)
    }
}

/// Configuration for the Zarr engine (`engine_type = "zarr"`).
///
/// Reads cloud-native multidimensional arrays (Zarr V2/V3) with CF-conventions
/// metadata from a **local** store (`data_path`) or a remote **S3/HTTP** store
/// (`endpoint` + `bucket` + `path`, or an `s3://`/`http(s)://` URL in
/// `data_path`). The grid must be geographic (WGS84 lat/lon).
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct ZarrConfig {
    /// Local path to the Zarr store root directory (the `.zarr` directory), or
    /// an `s3://` / `http(s)://` URL. Mutually exclusive with the S3
    /// `endpoint`/`bucket` source.
    pub data_path: Option<SourceUrl>,
    /// S3-compatible endpoint URL, e.g. "https://s3.eu-central-1.amazonaws.com".
    /// Required together with `bucket`.
    pub endpoint: Option<SourceUrl>,
    /// S3 bucket name. Required when `endpoint` is set.
    pub bucket: Option<String>,
    /// Path of the Zarr store within the bucket (S3 source), e.g.
    /// "zarr/2026/01/data/air_temperature_at_2_metres.zarr". Required for the
    /// remote source. For a local `data_path` it is an optional sub-path
    /// appended to the directory. Always relative, on every platform: no
    /// leading `/` or `\`, no drive (`C:`) and no `..` component.
    pub path: Option<String>,
    /// Zarr metadata version to read: `2` or `3`. Default: auto-detect
    /// (try V3 metadata, fall back to V2).
    pub zarr_version: Option<u8>,
    /// Optional variable filter — only expose these variables as parameters.
    /// Default: every data variable discovered in the store.
    pub parameters: Option<Vec<String>>,
    /// Poll interval in seconds. The store is re-read on this cadence so
    /// appended time steps surface without a reload. Default: 300 (5 min).
    #[serde(default = "default_zarr_poll_interval")]
    pub poll_interval_secs: u64,
    /// Chunk LRU cache size in MB. Caches full chunk-object bytes for the
    /// byte-range reader (most useful for the remote S3/HTTP backends).
    /// For Icechunk, bounds compressed chunk/range bytes shared across
    /// snapshots; 0 disables payload retention. Unset:
    /// [`DEFAULT_ZARR_CACHE_MB`]; `{ min, max }` leaves it to the memory
    /// plan within those bounds (#1313). The size is
    /// [`Self::effective_cache_mb`].
    #[serde(default)]
    pub cache_mb: Option<CacheSize>,
    /// Read the source as an **Icechunk** repository (transactional/versioned
    /// Zarr) rather than a plain Zarr store. Requires the server to be built
    /// with the `icechunk` feature. The repo location reuses `data_path`
    /// (local) or `endpoint`+`bucket`+`path` (S3); this table selects the
    /// version to read. See issue #335.
    pub icechunk: Option<IcechunkConfig>,
}

impl ZarrConfig {
    /// Defaults for an auto-discovered local Zarr store directory (#411):
    /// `data_path` is the store root, version auto-detected, every variable
    /// exposed, default poll/cache.
    pub fn auto_local(data_path: String) -> Self {
        ZarrConfig {
            data_path: Some(data_path.into()),
            endpoint: None,
            bucket: None,
            path: None,
            zarr_version: None,
            parameters: None,
            poll_interval_secs: default_zarr_poll_interval(),
            cache_mb: None,
            icechunk: None,
        }
    }

    /// The object or payload cache size in MiB: [`DEFAULT_ZARR_CACHE_MB`]
    /// when `cache_mb` is unset, a range's clamped into it.
    pub fn effective_cache_mb(&self) -> u64 {
        resolve_cache_size(self.cache_mb, DEFAULT_ZARR_CACHE_MB)
    }
}

/// Whether a Zarr `path` could leave the source root it is joined onto, by
/// the same rule on every platform (#1049): a root, a drive, or a `..`
/// component.
///
/// A root is a leading `/` or `\`, which also starts every other Windows
/// prefix (`\\server\share`, `\\?\`, `\\.\`); a drive is an ASCII letter
/// and a colon (`C:x`, `C:\x`). That is what `Path::has_root` and
/// `Component::Prefix` find on Windows, a superset of what they find on
/// Unix, where `\x` and `C:x` are plain names. `Path::is_absolute`, which
/// this replaces, differed by platform: on Windows it is false for `/x`
/// and `\x`, on Unix for `\x` and `C:x`.
fn zarr_path_escapes_its_root(path: &str) -> bool {
    let bytes = path.as_bytes();
    let rooted = matches!(bytes.first(), Some(b'/' | b'\\'));
    let drive = matches!(bytes, [letter, b':', ..] if letter.is_ascii_alphabetic());
    rooted || drive || path.split(['/', '\\']).any(|c| c == "..")
}

/// Icechunk settings for `[collections.zarr.icechunk]`.
///
/// At most one of `branch` / `tag` / `snapshot` may be set; the default is the
/// HEAD of branch `main`.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct IcechunkConfig {
    /// Per-collection decoded native chunk cache in MiB, separate from the
    /// compressed payload cache (`zarr.cache_mb`). 0 disables retention.
    /// Unset: [`DEFAULT_ZARR_CACHE_MB`]; `{ min, max }` leaves it to the
    /// memory plan within those bounds (#1313). The size is
    /// [`Self::effective_decoded_cache_mb`].
    #[serde(default)]
    pub decoded_cache_mb: Option<CacheSize>,
    /// Read the HEAD of this branch (default: `main`).
    pub branch: Option<String>,
    /// Read this tag.
    pub tag: Option<String>,
    /// Read this exact snapshot id (immutable).
    pub snapshot: Option<String>,
    /// S3 region for the repo's object store (e.g. "us-west-2"). Needed for
    /// AWS; ignored for the local backend.
    pub region: Option<String>,
    /// S3 path-style addressing (`endpoint/bucket/key`). Default `true` (works
    /// for S3-compatible endpoints and AWS regional endpoints); set `false` for
    /// virtual-host style. Ignored for the local backend.
    pub force_path_style: Option<bool>,
}

/// Observation table configuration for engine-postgis.
///
/// Three shapes are supported:
/// - `long` — EAV layout, one row per observation, parameter name stored in
///   `param_col`, value in `value_col`.
/// - `wide` — one row per (station, time), each parameter mapped to its own
///   column via `[[columns]]`.
/// - `per_parameter` — one table per parameter, listed under `[[tables]]`.
#[derive(Clone, Deserialize, PartialEq)]
pub struct PostgisConfig {
    /// Either the name of an env var holding the DSN, or — when
    /// `MC_ALLOW_INLINE_DB_URL=1` is set at config-load — a literal
    /// `postgres://` / `postgresql://` URL (dev ergonomics, WARN logged).
    pub dsn_env: String,
    /// Optional connection pool size. Hard-capped at 32 at validate time.
    pub pool_size: Option<u32>,
    /// The `pool_key` label of the pool's metrics, as written: `/metrics` can
    /// be public. Defaults to a short hash that names no user, host or
    /// database; the log says which database it is when the pool is created.
    pub pool_label: Option<String>,
    /// Metadata cache refresh cadence. Default 300 s.
    pub metadata_refresh_secs: Option<u64>,
    /// Most stations the cached location list holds (#1061). The stations
    /// table read and the observations-derived set both stop there; a list
    /// cut at it degrades the collection in `/health` and sets
    /// `postgis_locations_truncated`. Default
    /// [`POSTGIS_DEFAULT_MAX_LOCATIONS`], at most
    /// [`POSTGIS_MAX_LOCATIONS_CEILING`]. Not valid for the `events` shape,
    /// which has no location list.
    pub max_locations: Option<usize>,
    /// Optional stations table. When absent (mode A), or present but with a
    /// resolvable `observations.geom_col` (mode B, orphan fallback), location
    /// coordinates are derived from the observations table's own geometry —
    /// see [`PostgisObservationsConfig::obs_geom_available`].
    #[serde(default)]
    pub stations: Option<PostgisStationsConfig>,
    pub observations: PostgisObservationsConfig,
    #[serde(default)]
    pub parameters: Vec<PostgisParameterConfig>,
    /// Station shapes only: the WMS/Maps/Tiles station-symbol layers
    /// (#1063). Optional; the layers exist whenever `apis` lists a map API,
    /// with the defaults [`StationMapConfig`] documents.
    #[serde(default)]
    pub map: Option<StationMapConfig>,
}

/// Prints `dsn_env` only when it names a variable, never a literal DSN
/// (#1609).
impl std::fmt::Debug for PostgisConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Exhaustive, so a new field is shown or redacted on purpose.
        let Self {
            dsn_env,
            pool_size,
            pool_label,
            metadata_refresh_secs,
            max_locations,
            stations,
            observations,
            parameters,
            map,
        } = self;
        f.debug_struct("PostgisConfig")
            .field("dsn_env", &shown_env_var(dsn_env))
            .field("pool_size", pool_size)
            .field("pool_label", pool_label)
            .field("metadata_refresh_secs", metadata_refresh_secs)
            .field("max_locations", max_locations)
            .field("stations", stations)
            .field("observations", observations)
            .field("parameters", parameters)
            .field("map", map)
            .finish()
    }
}

/// `[postgis.map]`, `[bufr.map]` and `[csv.map]` (#1063, #1204): how a
/// station collection's map layers draw each station as a marker coloured by
/// its latest value. One shape for every station engine, checked at load by
/// [`validate_station_map`] (its messages name the section) and resolved by
/// [`crate::station_map::StationMapSettings::resolve`].
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct StationMapConfig {
    /// ISO 8601 duration: a frame at `TIME` shows each station's latest
    /// non-null value in `[TIME - max_age, TIME]`. Default `PT1H`, at most
    /// [`STATION_MAP_MAX_AGE_CEILING`].
    pub max_age: Option<String>,
    /// Marker diameter in output pixels. Default 6, at most
    /// [`STATION_MAP_MAX_MARKER_SIZE`].
    pub marker_size: Option<u32>,
    /// Draw the stations without a value in the window as markers in the
    /// palette's `nodata_color`, instead of leaving them out. Default
    /// `false`.
    pub draw_missing: Option<bool>,
    /// ISO 8601 duration: the TIME steps the layers advertise over the last
    /// [`STATION_MAP_TIME_WINDOW`], and what a requested `TIME` floors to.
    /// Default `PT10M`; whole seconds, from [`STATION_MAP_MIN_TIME_STEP`] to
    /// [`STATION_MAP_TIME_WINDOW`].
    pub time_step: Option<String>,
}

/// How far back from the latest observation the station map layers, and the
/// PostGIS events layer, advertise TIME steps (#504, #1063). Older frames
/// still render on an explicit `TIME`.
pub const STATION_MAP_TIME_WINDOW: chrono::TimeDelta = chrono::TimeDelta::hours(6);

/// Shortest `[<engine>.map] time_step` (#1063).
pub const STATION_MAP_MIN_TIME_STEP: chrono::TimeDelta = chrono::TimeDelta::minutes(1);

/// Longest `[<engine>.map] max_age` (#1063): a typo guard. A frame reads
/// every row of the window for every station, so a long one on a dense
/// network meets the frame's row cap first.
pub const STATION_MAP_MAX_AGE_CEILING: chrono::TimeDelta = chrono::TimeDelta::days(7);

/// Largest `[<engine>.map] marker_size`, in output pixels (#1063).
pub const STATION_MAP_MAX_MARKER_SIZE: u32 = 64;

/// Hard-fail validation of a [`StationMapConfig`]; `section` names it in the
/// messages: `postgis.map`, `bufr.map` or `csv.map`.
pub fn validate_station_map(
    id: &str,
    section: &str,
    map: &StationMapConfig,
) -> Result<(), crate::error::DataServerError> {
    use crate::error::DataServerError::Config;
    if let Some(raw) = map.max_age.as_deref() {
        let max_age = crate::datetime::parse_iso8601_duration(raw).map_err(|e| {
            Config(format!(
                "Collection '{id}': [{section}].max_age '{raw}' is not a valid ISO 8601 duration: {e}"
            ))
        })?;
        if max_age <= chrono::TimeDelta::zero() || max_age > STATION_MAP_MAX_AGE_CEILING {
            return Err(Config(format!(
                "Collection '{id}': [{section}].max_age '{raw}' must be positive and at most P{}D",
                STATION_MAP_MAX_AGE_CEILING.num_days()
            )));
        }
    }
    if let Some(size) = map.marker_size {
        if size == 0 || size > STATION_MAP_MAX_MARKER_SIZE {
            return Err(Config(format!(
                "Collection '{id}': [{section}].marker_size {size} is outside 1..={STATION_MAP_MAX_MARKER_SIZE}"
            )));
        }
    }
    if let Some(raw) = map.time_step.as_deref() {
        let step = crate::datetime::parse_iso8601_duration(raw).map_err(|e| {
            Config(format!(
                "Collection '{id}': [{section}].time_step '{raw}' is not a valid ISO 8601 duration: {e}"
            ))
        })?;
        if step.subsec_nanos() != 0
            || step < STATION_MAP_MIN_TIME_STEP
            || step > STATION_MAP_TIME_WINDOW
        {
            return Err(Config(format!(
                "Collection '{id}': [{section}].time_step '{raw}' must be whole seconds from PT1M to PT{}H",
                STATION_MAP_TIME_WINDOW.num_hours()
            )));
        }
    }
    Ok(())
}

/// A `[<engine>.map]` section no map API reads would be silently ignored:
/// reject one without `wms`, `maps` or `tiles` in `apis`.
fn require_map_api(
    id: &str,
    section: &str,
    apis: &[String],
) -> Result<(), crate::error::DataServerError> {
    if apis
        .iter()
        .any(|a| matches!(a.as_str(), "wms" | "maps" | "tiles"))
    {
        return Ok(());
    }
    Err(crate::error::DataServerError::Config(format!(
        "Collection '{id}': [{section}] needs a map API in apis (wms, maps or tiles)"
    )))
}

/// `[csv]` (#1204): options of a CSV collection. It holds only the
/// station-symbol layers' `[csv.map]` for now; any other key is a load
/// error.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct CsvConfig {
    /// The WMS/Maps/Tiles station-symbol layers (#1204). Optional; the
    /// layers exist whenever `apis` lists a map API, with the defaults
    /// [`StationMapConfig`] documents.
    #[serde(default)]
    pub map: Option<StationMapConfig>,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct PostgisStationsConfig {
    /// Qualified table name (`schema.table` or bare `table`).
    pub table: String,
    pub id_col: String,
    pub label_col: String,
    pub geom_col: String,
    #[serde(default)]
    pub property_cols: Vec<String>,
    /// Config-time-constant filter on the stations table, in the small
    /// grammar `validate_stations_where_clause` accepts. Never from requests.
    #[serde(default, rename = "where")]
    pub where_clause: Option<String>,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct PostgisObservationsConfig {
    /// One of `"long"`, `"wide"`, `"per_parameter"`.
    pub shape: String,
    /// Qualified table name. Required for `long` and `wide`, forbidden for
    /// `per_parameter` (per-parameter tables are listed under `[[tables]]`).
    pub table: Option<String>,
    /// Column joining observations to a row in `stations.table`.
    /// Required for all shapes (may be overridden per-table in `per_parameter`).
    pub station_fk_col: Option<String>,
    /// Timestamp column. Required for all shapes (inheritable in `per_parameter`).
    pub time_col: Option<String>,
    /// Mandatory when the mapped `time_col` is `timestamp without time zone`.
    /// IANA TZ name (e.g. `"UTC"`, `"Europe/Helsinki"`). Runtime type
    /// assertion via `information_schema.columns` is a TODO — see #110.
    pub time_col_tz: Option<String>,
    /// EAV parameter-name column. Only valid for `shape = "long"`.
    pub param_col: Option<String>,
    /// EAV value column. Valid for `long`; inheritable for `per_parameter`.
    pub value_col: Option<String>,
    /// Optional geometry column on the observations side (used in
    /// orphan-station handling — see plan doc amendment E).
    pub geom_col: Option<String>,
    /// Time window for deriving the location list from the observations table
    /// (only relevant when `geom_col` drives location derivation). ISO 8601
    /// duration (e.g. `"PT24H"`, `"P7D"`) — only stations that reported within
    /// this window of "now" are advertised, which keeps the `DISTINCT ON` scan
    /// on recent hypertable chunks (fast) instead of full history. Defaults to
    /// 24h when absent; set to `"all"` for full history (a climate-style
    /// collection — needs a role `statement_timeout` large enough to scan the
    /// whole table, or a pre-materialized locations table).
    pub locations_window: Option<String>,
    /// `wide` shape: one entry per parameter → column mapping.
    #[serde(default)]
    pub columns: Vec<PostgisObservationColumn>,
    /// `per_parameter` shape: one entry per parameter → table mapping.
    #[serde(default)]
    pub tables: Vec<PostgisObservationTable>,
    /// `events` shape: unique/tiebreak column for deterministic ordering
    /// (`ORDER BY time DESC, id`). Required for `events`, forbidden otherwise.
    #[serde(default)]
    pub id_col: Option<String>,
    /// Optional per-event attribute columns, `events` shape only (#616).
    /// Omitted means the attribute is not populated — never defaulted, so a
    /// consumer can tell "not reported" from "reported as zero".
    #[serde(default)]
    pub cloud_indicator_col: Option<String>,
    #[serde(default)]
    pub peak_current_col: Option<String>,
    /// `events` shape: window applied when a query carries no `datetime`
    /// (ISO 8601 duration, e.g. `"PT1H"`; that is also the default). Event
    /// tables are never scanned over full history by an unqualified query.
    #[serde(default)]
    pub default_datetime: Option<String>,
    /// `events` shape: advertised spatial extent `[west, south, east, north]`
    /// (CRS84). Static config — computing `ST_Extent` over a large event
    /// table on every metadata refresh is a full-scan trap.
    #[serde(default)]
    pub extent_bbox: Option<[f64; 4]>,
    /// Guaranteed event detection footprint, independent of advertised extent.
    /// Unconfigured coverage is unknown; never infer it from event positions.
    #[serde(default)]
    pub coverage_bbox: Option<[f64; 4]>,
}

impl PostgisObservationsConfig {
    /// Whether the observations side carries a resolvable geometry column for
    /// every queried table — the precondition for deriving locations from the
    /// observations table (modes A and B). For `long`/`wide` this is just
    /// `geom_col`; for `per_parameter` every `[[tables]]` entry must resolve a
    /// geom (its own `geom_col`, else the inherited `observations.geom_col`).
    pub fn obs_geom_available(&self) -> bool {
        match self.shape.as_str() {
            "per_parameter" => {
                !self.tables.is_empty()
                    && self
                        .tables
                        .iter()
                        .all(|t| t.geom_col.is_some() || self.geom_col.is_some())
            }
            // long / wide (and any not-yet-validated shape): single table.
            _ => self.geom_col.is_some(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct PostgisObservationColumn {
    pub parameter: String,
    pub column: String,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct PostgisObservationTable {
    pub parameter: String,
    pub table: String,
    pub station_fk_col: Option<String>,
    pub time_col: Option<String>,
    pub time_col_tz: Option<String>,
    pub value_col: Option<String>,
    pub geom_col: Option<String>,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct PostgisParameterConfig {
    pub name: String,
    pub label: String,
    pub unit: String,
    pub observed_property: Option<String>,
    /// For `long`: the string literal stored in `param_col`.
    /// For `wide`/`per_parameter`: column/table key. Defaults to `name`.
    pub source_key: Option<String>,
    /// Inclusive `[min, max]` of the values that are observations (#1210).
    /// A value outside it is served as null, so a series keeps its time and
    /// the latest-value reads (station map layers, a station grid over the
    /// collection) skip it. Optional. A list rather than `[f64; 2]`, whose
    /// TOML parse ignores a third number: the check below wants exactly two.
    #[serde(default)]
    pub valid_range: Option<Vec<f64>>,
    /// Values a source stores for "missing" instead of NULL (#1210), such as
    /// `[-32766]`: served as null, like a value outside `valid_range`. At most
    /// [`POSTGIS_MAX_MISSING_VALUES`]. Optional.
    #[serde(default)]
    pub missing_values: Vec<f64>,
}

/// Most `missing_values` one `[[postgis.parameters]]` entry lists (#1210):
/// sentinels are a handful of codes, and each statement binds them all.
pub const POSTGIS_MAX_MISSING_VALUES: usize = 16;

impl PostgisParameterConfig {
    /// Check `valid_range` and `missing_values` (#1210): finite numbers,
    /// `min <= max`, at most [`POSTGIS_MAX_MISSING_VALUES`] sentinels. Config
    /// load and engine-postgis's resolve both run it.
    pub fn check_value_filter(&self) -> Result<(), String> {
        if let Some(range) = &self.valid_range {
            let &[min, max] = range.as_slice() else {
                return Err(format!(
                    "valid_range must be two numbers [min, max], got {}",
                    range.len()
                ));
            };
            if !(min.is_finite() && max.is_finite()) {
                return Err(format!(
                    "valid_range [{min}, {max}] must be two finite numbers"
                ));
            }
            if min > max {
                return Err(format!(
                    "valid_range [{min}, {max}] has its minimum above its maximum"
                ));
            }
        }
        if self.missing_values.len() > POSTGIS_MAX_MISSING_VALUES {
            return Err(format!(
                "missing_values lists {} values, at most {POSTGIS_MAX_MISSING_VALUES}",
                self.missing_values.len()
            ));
        }
        if let Some(v) = self.missing_values.iter().find(|v| !v.is_finite()) {
            return Err(format!("missing_values entry {v} is not a finite number"));
        }
        Ok(())
    }
}

/// Byte-level check for `^[A-Za-z_][A-Za-z0-9_]{0,62}$` — no regex dep.
/// Used by config validation and (re-exported) by engine-postgis identifier checks.
pub fn is_valid_sql_identifier(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() || bytes.len() > 63 {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Validate a qualified table name (`schema.table` or bare `table`). Returns
/// the (schema, table) pair with schema defaulted to `"public"`.
pub fn validate_qualified_table(name: &str) -> Result<(&str, &str), String> {
    let parts: Vec<&str> = name.split('.').collect();
    let (schema, table) = match parts.len() {
        1 => ("public", parts[0]),
        2 => (parts[0], parts[1]),
        _ => return Err(format!("invalid qualified table name '{name}'")),
    };
    if !is_valid_sql_identifier(schema) {
        return Err(format!("invalid schema identifier '{schema}' in '{name}'"));
    }
    if !is_valid_sql_identifier(table) {
        return Err(format!("invalid table identifier '{table}' in '{name}'"));
    }
    Ok((schema, table))
}

/// Default `[postgis] max_locations` (#1061): the most stations a postgis
/// collection caches. Sized by memory: a cached station with a name and three
/// properties measures ≈ 613 B across the metadata snapshot (engine-postgis
/// `metadata::tests::footprint`), so 200 000 stations is ≈ 120 MB resident
/// and ≈ 0.3 GB while a refresh holds the old snapshot and the query's rows.
/// That covers national and continental networks, closed stations included,
/// with headroom; memory follows the stations actually loaded, not the cap.
pub const POSTGIS_DEFAULT_MAX_LOCATIONS: usize = 200_000;

/// Hard ceiling on `[postgis] max_locations` (#1061), checked at config load:
/// ≈ 0.6 GB resident and ≈ 1.5 GB at a refresh by the same measure. It keeps
/// a typo from removing the bound; the engine-postgis README lists what else
/// grows with the list.
pub const POSTGIS_MAX_LOCATIONS_CEILING: usize = 1_000_000;

fn looks_like_db_url(s: &str) -> bool {
    s.starts_with("postgres://") || s.starts_with("postgresql://")
}

fn validate_tz_name(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'/' || b == b'-' || b == b'+')
}

/// Hard-fail validation for a `PostgisConfig`. Runs at load time via
/// `ServerConfig::validate()`; see issue #101 for the rule list.
fn validate_postgis(id: &str, cfg: &PostgisConfig) -> Result<(), crate::error::DataServerError> {
    use crate::error::DataServerError::Config;

    // -- DSN / inline-URL opt-in ------------------------------------------
    if cfg.dsn_env.is_empty() {
        return Err(Config(format!(
            "Collection '{id}': [postgis].dsn_env must be set (env var name, or literal URL with MC_ALLOW_INLINE_DB_URL=1)"
        )));
    }
    if looks_like_db_url(&cfg.dsn_env)
        && std::env::var("MC_ALLOW_INLINE_DB_URL").ok().as_deref() != Some("1")
    {
        return Err(Config(format!(
            "Collection '{id}': [postgis].dsn_env looks like a literal database URL — use an env var name, or set MC_ALLOW_INLINE_DB_URL=1 to opt in"
        )));
    }
    if !looks_like_db_url(&cfg.dsn_env) && !is_valid_env_var_name(&cfg.dsn_env) {
        return Err(Config(format!(
            "Collection '{id}': [postgis].dsn_env is not a valid env var name (its value is \
             not shown: it may be a connection string)"
        )));
    }

    // -- pool_size cap ----------------------------------------------------
    if let Some(n) = cfg.pool_size {
        if n == 0 {
            return Err(Config(format!(
                "Collection '{id}': [postgis].pool_size must be > 0"
            )));
        }
        if n > 32 {
            return Err(Config(format!(
                "Collection '{id}': [postgis].pool_size {n} exceeds hard cap 32"
            )));
        }
    }

    // -- max_locations (#1061) --------------------------------------------
    if let Some(n) = cfg.max_locations {
        if cfg.observations.shape == "events" {
            return Err(Config(format!(
                "Collection '{id}': [postgis].max_locations is not valid for observations.shape 'events' (it has no location list)"
            )));
        }
        if n == 0 {
            return Err(Config(format!(
                "Collection '{id}': [postgis].max_locations must be > 0"
            )));
        }
        if n > POSTGIS_MAX_LOCATIONS_CEILING {
            return Err(Config(format!(
                "Collection '{id}': [postgis].max_locations {n} exceeds the hard ceiling {POSTGIS_MAX_LOCATIONS_CEILING}"
            )));
        }
    }

    // -- map (#1063) --------------------------------------------------------
    if let Some(map) = &cfg.map {
        if cfg.observations.shape == "events" {
            return Err(Config(format!(
                "Collection '{id}': [postgis.map] is not valid for observations.shape 'events' (its strike layer has fixed settings)"
            )));
        }
        validate_station_map(id, "postgis.map", map)?;
    }

    // -- parameters list --------------------------------------------------
    if cfg.parameters.is_empty() {
        return Err(Config(format!(
            "Collection '{id}': [postgis] requires at least one [[parameters]] entry"
        )));
    }
    let mut param_names = std::collections::HashSet::new();
    for p in &cfg.parameters {
        if p.name.is_empty() {
            return Err(Config(format!(
                "Collection '{id}': parameter has an empty 'name' field"
            )));
        }
        if !param_names.insert(p.name.as_str()) {
            return Err(Config(format!(
                "Collection '{id}': duplicate parameter name '{}'",
                p.name
            )));
        }
        if p.label.is_empty() {
            return Err(Config(format!(
                "Collection '{id}': parameter '{}' has empty 'label'",
                p.name
            )));
        }
        if p.unit.is_empty() {
            return Err(Config(format!(
                "Collection '{id}': parameter '{}' has empty 'unit'",
                p.name
            )));
        }
        p.check_value_filter()
            .map_err(|e| Config(format!("Collection '{id}': parameter '{}' {e}", p.name)))?;
    }

    // -- stations (optional) ----------------------------------------------
    // The stations table may be omitted entirely (mode A): locations are then
    // derived from the observations table's own geometry. When present, all
    // identifiers are validated exactly as before. The `events` shape has no
    // station concept at all — a stations table is rejected outright.
    if cfg.observations.shape == "events" {
        if cfg.stations.is_some() {
            return Err(Config(format!(
                "Collection '{id}': observations.shape 'events' does not use a [postgis.stations] table — every event row carries its own geometry"
            )));
        }
    } else if let Some(s) = &cfg.stations {
        validate_qualified_table(&s.table)
            .map_err(|e| Config(format!("Collection '{id}': stations.table: {e}")))?;
        for (field, value) in [
            ("id_col", &s.id_col),
            ("label_col", &s.label_col),
            ("geom_col", &s.geom_col),
        ] {
            if !is_valid_sql_identifier(value) {
                return Err(Config(format!(
                    "Collection '{id}': stations.{field} '{value}' is not a valid SQL identifier"
                )));
            }
        }
        for (i, col) in s.property_cols.iter().enumerate() {
            if !is_valid_sql_identifier(col) {
                return Err(Config(format!(
                    "Collection '{id}': stations.property_cols[{i}] '{col}' is not a valid SQL identifier"
                )));
            }
        }
        if let Some(w) = s.where_clause.as_deref() {
            validate_stations_where_clause(id, w)?;
        }
    } else if !cfg.observations.obs_geom_available() {
        // No stations table AND no resolvable observations geometry — there is
        // no way to place any location. Reject with an actionable message.
        return Err(Config(format!(
            "Collection '{id}': no [postgis.stations] table and no resolvable observations geometry — set observations.geom_col (per_parameter: on every table or as the shared default) or add a [postgis.stations] table"
        )));
    }

    // -- observations (shape-dependent) -----------------------------------
    let o = &cfg.observations;
    // The events-only fields are meaningless on station shapes — reject
    // rather than silently ignore (the silently-dropped-config footgun).
    if o.shape != "events" {
        for (field, present) in [
            ("id_col", o.id_col.is_some()),
            ("default_datetime", o.default_datetime.is_some()),
            ("extent_bbox", o.extent_bbox.is_some()),
            ("coverage_bbox", o.coverage_bbox.is_some()),
        ] {
            if present {
                return Err(Config(format!(
                    "Collection '{id}': observations.{field} is only valid for observations.shape 'events'"
                )));
            }
        }
    }
    match o.shape.as_str() {
        "long" => validate_observations_long(id, o)?,
        "wide" => validate_observations_wide(id, o)?,
        "per_parameter" => validate_observations_per_parameter(id, o)?,
        "events" => validate_observations_events(id, o)?,
        other => {
            return Err(Config(format!(
                "Collection '{id}': observations.shape '{other}' is not one of 'long', 'wide', 'per_parameter', 'events'"
            )));
        }
    }

    // -- observations.locations_window (optional) -------------------------
    // ISO 8601 duration, or the sentinel "all" (full history). Absent ⇒ 24h
    // default (applied at engine resolve). Validate the string parses now so a
    // typo fails at config load, not at the first metadata refresh.
    if let Some(w) = o.locations_window.as_deref() {
        if o.shape == "events" {
            return Err(Config(format!(
                "Collection '{id}': observations.locations_window is not valid for shape 'events' (no locations are derived) — use default_datetime for the query window"
            )));
        }
        if !w.eq_ignore_ascii_case("all") {
            crate::datetime::parse_iso8601_duration(w).map_err(|e| {
                Config(format!(
                    "Collection '{id}': observations.locations_window '{w}' is not a valid ISO 8601 duration (or \"all\"): {e}"
                ))
            })?;
        }
    }

    // -- parameters cross-ref --------------------------------------------
    match o.shape.as_str() {
        "wide" => {
            let cols: std::collections::HashSet<&str> =
                o.columns.iter().map(|c| c.parameter.as_str()).collect();
            for p in &cfg.parameters {
                let key = p.source_key.as_deref().unwrap_or(p.name.as_str());
                if !cols.contains(key) {
                    return Err(Config(format!(
                        "Collection '{id}': parameter '{}' (source_key '{key}') is not mapped in observations.columns",
                        p.name
                    )));
                }
            }
        }
        "per_parameter" => {
            let tables: std::collections::HashSet<&str> =
                o.tables.iter().map(|t| t.parameter.as_str()).collect();
            for p in &cfg.parameters {
                let key = p.source_key.as_deref().unwrap_or(p.name.as_str());
                if !tables.contains(key) {
                    return Err(Config(format!(
                        "Collection '{id}': parameter '{}' (source_key '{key}') is not mapped in observations.tables",
                        p.name
                    )));
                }
            }
        }
        "events" => {
            // For events the source_key IS the column name emitted into SQL
            // (there is no columns/tables mapping to launder it through), so
            // it must pass the identifier whitelist here.
            for p in &cfg.parameters {
                let key = p.source_key.as_deref().unwrap_or(p.name.as_str());
                if !is_valid_sql_identifier(key) {
                    return Err(Config(format!(
                        "Collection '{id}': parameter '{}' source_key '{key}' is not a valid SQL identifier (events source_keys are column names)",
                        p.name
                    )));
                }
            }
        }
        _ => {} // long: source_key is a string literal, no cross-ref
    }

    Ok(())
}

fn validate_observations_events(
    id: &str,
    o: &PostgisObservationsConfig,
) -> Result<(), crate::error::DataServerError> {
    use crate::error::DataServerError::Config;

    let table = o.table.as_deref().ok_or_else(|| {
        Config(format!(
            "Collection '{id}': observations.shape 'events' requires observations.table"
        ))
    })?;
    validate_qualified_table(table)
        .map_err(|e| Config(format!("Collection '{id}': observations.table: {e}")))?;

    for (field, value) in [
        ("time_col", &o.time_col),
        ("geom_col", &o.geom_col),
        ("id_col", &o.id_col),
    ] {
        let v = value.as_deref().ok_or_else(|| {
            Config(format!(
                "Collection '{id}': observations.shape 'events' requires observations.{field}"
            ))
        })?;
        if !is_valid_sql_identifier(v) {
            return Err(Config(format!(
                "Collection '{id}': observations.{field} '{v}' is not a valid SQL identifier"
            )));
        }
    }

    for (field, present) in [
        ("station_fk_col", o.station_fk_col.is_some()),
        ("param_col", o.param_col.is_some()),
        ("value_col", o.value_col.is_some()),
        ("columns", !o.columns.is_empty()),
        ("tables", !o.tables.is_empty()),
    ] {
        if present {
            return Err(Config(format!(
                "Collection '{id}': observations.{field} is not valid for shape 'events'"
            )));
        }
    }

    if let Some(tz) = &o.time_col_tz {
        if !validate_tz_name(tz) {
            return Err(Config(format!(
                "Collection '{id}': observations.time_col_tz '{tz}' is not a valid IANA-like name"
            )));
        }
    }

    if let Some(w) = o.default_datetime.as_deref() {
        crate::datetime::parse_iso8601_duration(w).map_err(|e| {
            Config(format!(
                "Collection '{id}': observations.default_datetime '{w}' is not a valid ISO 8601 duration: {e}"
            ))
        })?;
    }

    // Required, not optional: with no stations there is no other source of a
    // spatial extent — omitting it would silently publish a collection with
    // no `extent.spatial` at all.
    let Some([west, south, east, north]) = o.extent_bbox else {
        return Err(Config(format!(
            "Collection '{id}': observations.shape 'events' requires observations.extent_bbox (the only spatial-extent source for a station-less collection)"
        )));
    };
    let ok = west < east
        && south < north
        && (-180.0..=180.0).contains(&west)
        && (-180.0..=180.0).contains(&east)
        && (-90.0..=90.0).contains(&south)
        && (-90.0..=90.0).contains(&north);
    if !ok {
        return Err(Config(format!(
            "Collection '{id}': observations.extent_bbox must be [west, south, east, north] in CRS84 with west < east and south < north"
        )));
    }

    if let Some([w, s, e, n]) = o.coverage_bbox {
        if !(w < e
            && s < n
            && (-180.0..=180.0).contains(&w)
            && (-180.0..=180.0).contains(&e)
            && (-90.0..=90.0).contains(&s)
            && (-90.0..=90.0).contains(&n))
        {
            return Err(Config(format!(
                "Collection '{id}': observations.coverage_bbox must be a finite CRS84 bbox"
            )));
        }
    }

    Ok(())
}

/// Accept a `stations.where` filter only in the grammar of
/// [`where_clause`]: the engine inlines it into its SQL. Anything richer
/// belongs in a SQL `VIEW`, the documented exit strategy.
fn validate_stations_where_clause(id: &str, w: &str) -> Result<(), crate::error::DataServerError> {
    where_clause::check(w).map_err(|e| {
        crate::error::DataServerError::Config(format!(
            "Collection '{id}': stations.where {e}. It takes `column OP literal`, \
             `column IN (literal, ...)` and `column IS [NOT] NULL`, joined by AND, OR and \
             parentheses; for any other filter, point stations.table at a SQL VIEW"
        ))
    })
}

/// An environment variable's name as `Debug` shows it: not when it cannot be
/// one, as a secret pasted in its place.
fn shown_env_var(name: &str) -> &str {
    match is_valid_env_var_name(name) {
        true => name,
        false => REDACTED,
    }
}

fn is_valid_env_var_name(s: &str) -> bool {
    !s.is_empty()
        && s.bytes().enumerate().all(|(i, b)| match (i, b) {
            (0, b'0'..=b'9') => false,
            (_, b'A'..=b'Z') | (_, b'a'..=b'z') | (_, b'0'..=b'9') | (_, b'_') => true,
            _ => false,
        })
}

fn validate_observations_long(
    id: &str,
    o: &PostgisObservationsConfig,
) -> Result<(), crate::error::DataServerError> {
    use crate::error::DataServerError::Config;

    let table = o.table.as_deref().ok_or_else(|| {
        Config(format!(
            "Collection '{id}': observations.shape = 'long' requires observations.table"
        ))
    })?;
    validate_qualified_table(table)
        .map_err(|e| Config(format!("Collection '{id}': observations.table: {e}")))?;

    let required = [
        ("station_fk_col", &o.station_fk_col),
        ("time_col", &o.time_col),
        ("param_col", &o.param_col),
        ("value_col", &o.value_col),
    ];
    for (field, value) in required {
        let v = value.as_deref().ok_or_else(|| {
            Config(format!(
                "Collection '{id}': observations.shape = 'long' requires observations.{field}"
            ))
        })?;
        if !is_valid_sql_identifier(v) {
            return Err(Config(format!(
                "Collection '{id}': observations.{field} '{v}' is not a valid SQL identifier"
            )));
        }
    }

    if !o.columns.is_empty() {
        return Err(Config(format!(
            "Collection '{id}': observations.shape = 'long' does not allow [[observations.columns]]"
        )));
    }
    if !o.tables.is_empty() {
        return Err(Config(format!(
            "Collection '{id}': observations.shape = 'long' does not allow [[observations.tables]]"
        )));
    }

    if let Some(tz) = &o.time_col_tz {
        if !validate_tz_name(tz) {
            return Err(Config(format!(
                "Collection '{id}': observations.time_col_tz '{tz}' is not a valid IANA-like name"
            )));
        }
    }
    if let Some(g) = &o.geom_col {
        if !is_valid_sql_identifier(g) {
            return Err(Config(format!(
                "Collection '{id}': observations.geom_col '{g}' is not a valid SQL identifier"
            )));
        }
    }
    Ok(())
}

fn validate_observations_wide(
    id: &str,
    o: &PostgisObservationsConfig,
) -> Result<(), crate::error::DataServerError> {
    use crate::error::DataServerError::Config;

    let table = o.table.as_deref().ok_or_else(|| {
        Config(format!(
            "Collection '{id}': observations.shape = 'wide' requires observations.table"
        ))
    })?;
    validate_qualified_table(table)
        .map_err(|e| Config(format!("Collection '{id}': observations.table: {e}")))?;

    for (field, value) in [
        ("station_fk_col", &o.station_fk_col),
        ("time_col", &o.time_col),
    ] {
        let v = value.as_deref().ok_or_else(|| {
            Config(format!(
                "Collection '{id}': observations.shape = 'wide' requires observations.{field}"
            ))
        })?;
        if !is_valid_sql_identifier(v) {
            return Err(Config(format!(
                "Collection '{id}': observations.{field} '{v}' is not a valid SQL identifier"
            )));
        }
    }

    if o.param_col.is_some() {
        return Err(Config(format!(
            "Collection '{id}': observations.shape = 'wide' does not allow observations.param_col"
        )));
    }
    if o.value_col.is_some() {
        return Err(Config(format!(
            "Collection '{id}': observations.shape = 'wide' does not allow observations.value_col (use [[observations.columns]])"
        )));
    }
    if !o.tables.is_empty() {
        return Err(Config(format!(
            "Collection '{id}': observations.shape = 'wide' does not allow [[observations.tables]]"
        )));
    }
    if o.columns.is_empty() {
        return Err(Config(format!(
            "Collection '{id}': observations.shape = 'wide' requires at least one [[observations.columns]] entry"
        )));
    }
    let mut seen = std::collections::HashSet::new();
    for (i, c) in o.columns.iter().enumerate() {
        if c.parameter.is_empty() {
            return Err(Config(format!(
                "Collection '{id}': observations.columns[{i}] has empty 'parameter'"
            )));
        }
        if !seen.insert(c.parameter.as_str()) {
            return Err(Config(format!(
                "Collection '{id}': observations.columns has duplicate parameter '{}'",
                c.parameter
            )));
        }
        if !is_valid_sql_identifier(&c.column) {
            return Err(Config(format!(
                "Collection '{id}': observations.columns[{i}].column '{}' is not a valid SQL identifier",
                c.column
            )));
        }
    }
    if let Some(tz) = &o.time_col_tz {
        if !validate_tz_name(tz) {
            return Err(Config(format!(
                "Collection '{id}': observations.time_col_tz '{tz}' is not a valid IANA-like name"
            )));
        }
    }
    if let Some(g) = &o.geom_col {
        if !is_valid_sql_identifier(g) {
            return Err(Config(format!(
                "Collection '{id}': observations.geom_col '{g}' is not a valid SQL identifier"
            )));
        }
    }
    Ok(())
}

fn validate_observations_per_parameter(
    id: &str,
    o: &PostgisObservationsConfig,
) -> Result<(), crate::error::DataServerError> {
    use crate::error::DataServerError::Config;

    if o.table.is_some() {
        return Err(Config(format!(
            "Collection '{id}': observations.shape = 'per_parameter' does not allow observations.table (tables go under [[observations.tables]])"
        )));
    }
    if o.param_col.is_some() {
        return Err(Config(format!(
            "Collection '{id}': observations.shape = 'per_parameter' does not allow observations.param_col"
        )));
    }
    if !o.columns.is_empty() {
        return Err(Config(format!(
            "Collection '{id}': observations.shape = 'per_parameter' does not allow [[observations.columns]]"
        )));
    }
    if o.tables.is_empty() {
        return Err(Config(format!(
            "Collection '{id}': observations.shape = 'per_parameter' requires at least one [[observations.tables]] entry"
        )));
    }

    // Observations-level defaults (optional, inheritable per-table).
    for (field, value) in [
        ("station_fk_col", &o.station_fk_col),
        ("time_col", &o.time_col),
        ("value_col", &o.value_col),
        ("geom_col", &o.geom_col),
    ] {
        if let Some(v) = value.as_deref() {
            if !is_valid_sql_identifier(v) {
                return Err(Config(format!(
                    "Collection '{id}': observations.{field} '{v}' is not a valid SQL identifier"
                )));
            }
        }
    }
    if let Some(tz) = &o.time_col_tz {
        if !validate_tz_name(tz) {
            return Err(Config(format!(
                "Collection '{id}': observations.time_col_tz '{tz}' is not a valid IANA-like name"
            )));
        }
    }

    let mut seen_params = std::collections::HashSet::new();
    for (i, t) in o.tables.iter().enumerate() {
        if t.parameter.is_empty() {
            return Err(Config(format!(
                "Collection '{id}': observations.tables[{i}] has empty 'parameter'"
            )));
        }
        if !seen_params.insert(t.parameter.as_str()) {
            return Err(Config(format!(
                "Collection '{id}': observations.tables has duplicate parameter '{}'",
                t.parameter
            )));
        }
        validate_qualified_table(&t.table).map_err(|e| {
            Config(format!(
                "Collection '{id}': observations.tables[{i}].table: {e}"
            ))
        })?;

        // Resolve each column: per-table override wins, otherwise inherit.
        let resolved = [
            (
                "station_fk_col",
                t.station_fk_col.as_deref().or(o.station_fk_col.as_deref()),
            ),
            ("time_col", t.time_col.as_deref().or(o.time_col.as_deref())),
            (
                "value_col",
                t.value_col.as_deref().or(o.value_col.as_deref()),
            ),
        ];
        for (field, value) in resolved {
            let v = value.ok_or_else(|| {
                Config(format!(
                    "Collection '{id}': observations.tables[{i}] ('{}') missing '{field}' (no per-table override and no observations-level default)",
                    t.parameter
                ))
            })?;
            if !is_valid_sql_identifier(v) {
                return Err(Config(format!(
                    "Collection '{id}': observations.tables[{i}].{field} '{v}' is not a valid SQL identifier"
                )));
            }
        }

        if let Some(tz) = &t.time_col_tz {
            if !validate_tz_name(tz) {
                return Err(Config(format!(
                    "Collection '{id}': observations.tables[{i}].time_col_tz '{tz}' is not a valid IANA-like name"
                )));
            }
        }
        if let Some(g) = &t.geom_col {
            if !is_valid_sql_identifier(g) {
                return Err(Config(format!(
                    "Collection '{id}': observations.tables[{i}].geom_col '{g}' is not a valid SQL identifier"
                )));
            }
        }
    }
    Ok(())
}

impl ServerConfig {
    /// Load config from a TOML file. If `collections_dir` is set, also loads
    /// per-file collection configs from that directory. Returns the config and
    /// a list of warning messages for the caller to log.
    pub fn from_file(path: &str) -> Result<(Self, Vec<String>), crate::error::DataServerError> {
        let config_path = std::path::Path::new(path);
        let content = std::fs::read_to_string(config_path).map_err(|e| {
            crate::error::DataServerError::Config(format!("Failed to read {path}: {e}"))
        })?;
        let mut config: Self = toml::from_str(&content).map_err(|e| {
            crate::error::DataServerError::Config(format!(
                "Failed to parse config {path}: {}",
                crate::redact::toml_error(&content, &e)
            ))
        })?;

        let mut warnings = config.security_warnings();

        // Load per-file collection configs from collections_dir
        if let Some(ref dir) = config.server.collections_dir {
            let config_parent = config_path
                .parent()
                .unwrap_or_else(|| std::path::Path::new("."));
            let collections_dir = config_parent.join(dir);
            let collections_dir = collections_dir.canonicalize().map_err(|e| {
                crate::error::DataServerError::Config(format!(
                    "collections_dir '{}': {e}",
                    collections_dir.display()
                ))
            })?;

            let (dir_collections, dir_warnings) = Self::load_collections_dir(&collections_dir)?;
            warnings.extend(dir_warnings);
            config.collections.extend(dir_collections);
        }

        config.validate()?;
        warnings.extend(config.collection_id_warnings());
        Ok((config, warnings))
    }

    /// Load all `.toml` files from a directory, each containing one `CollectionConfig`.
    /// Returns the collections and a list of warning messages for the caller to log.
    pub fn load_collections_dir(
        dir: &std::path::Path,
    ) -> Result<(Vec<CollectionConfig>, Vec<String>), crate::error::DataServerError> {
        let entries = std::fs::read_dir(dir).map_err(|e| {
            crate::error::DataServerError::Config(format!(
                "collections_dir '{}': {e}",
                dir.display()
            ))
        })?;

        let mut files: Vec<std::path::PathBuf> = entries
            .filter_map(|entry| {
                let entry = entry.ok()?;
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) == Some("toml") && path.is_file() {
                    Some(path)
                } else {
                    None
                }
            })
            .collect();

        // Deterministic byte-order sort by filename
        files.sort_unstable();

        let mut warnings = Vec::new();

        if files.is_empty() {
            warnings.push(format!(
                "collections_dir '{}' contains no .toml files",
                dir.display()
            ));
        }

        let mut collections = Vec::new();
        for file_path in &files {
            let filename = file_path.file_name().unwrap_or_default().to_string_lossy();

            let content = std::fs::read_to_string(file_path).map_err(|e| {
                crate::error::DataServerError::Config(format!("Failed to read {filename}: {e}"))
            })?;

            let invalid = |e: toml::de::Error| {
                crate::error::DataServerError::Config(format!(
                    "Failed to parse {filename}: {}",
                    crate::redact::toml_error(&content, &e)
                ))
            };
            let raw: toml::Table = toml::from_str(&content).map_err(invalid)?;
            // style_bundles and colormaps must live in config.toml; serde
            // silently drops them on CollectionConfig, which makes the later
            // "not defined" / "unknown colormap" error confusing.
            if raw.contains_key("style_bundles") {
                return Err(crate::error::DataServerError::Config(format!(
                    "{filename}: [[style_bundles]] is not allowed in per-collection files — \
                     move the block to the top-level config.toml"
                )));
            }
            if raw.contains_key("colormaps") {
                return Err(crate::error::DataServerError::Config(format!(
                    "{filename}: [[colormaps]] is not allowed in per-collection files — \
                     move the block to the top-level config.toml (or a colormaps_dir file)"
                )));
            }
            if raw.contains_key("mcp") {
                return Err(crate::error::DataServerError::Config(format!(
                    "{filename}: [mcp] is not allowed in per-collection files — \
                     move the block to the top-level config.toml"
                )));
            }
            if raw.contains_key("memory") {
                return Err(crate::error::DataServerError::Config(format!(
                    "{filename}: [memory] and [memory.caches] are not allowed in \
                     per-collection files — move the block to the top-level config.toml"
                )));
            }
            if raw.contains_key("parameter_defaults") {
                return Err(crate::error::DataServerError::Config(format!(
                    "{filename}: [[parameter_defaults]] is not allowed in per-collection \
                     files — move the block to the top-level config.toml"
                )));
            }
            // A collection file's [discovery] is the collection's; the
            // catalogue is server-wide.
            if raw
                .get("discovery")
                .and_then(toml::Value::as_table)
                .is_some_and(|d| d.contains_key("catalogue"))
            {
                return Err(crate::error::DataServerError::Config(format!(
                    "{filename}: [discovery] catalogue is not allowed in per-collection \
                     files — set it in the top-level config.toml's [discovery]"
                )));
            }
            // From the text, not `raw`: its errors know their line.
            let collection: CollectionConfig = toml::from_str(&content).map_err(invalid)?;

            // Warn if filename stem differs from collection id
            let stem = file_path.file_stem().unwrap_or_default().to_string_lossy();
            if stem != collection.id {
                warnings.push(format!(
                    "{filename}: filename stem '{stem}' differs from collection id '{}'",
                    collection.id
                ));
            }

            collections.push(collection);
        }

        Ok((collections, warnings))
    }

    /// Validate configuration for common errors before starting the server.
    pub fn validate(&self) -> Result<(), crate::error::DataServerError> {
        // Trimmed at load: an all-whitespace value arrives here as "".
        if self.server.state_dir.as_deref() == Some("") {
            return Err(crate::error::DataServerError::Config(
                "[server] state_dir must not be empty; omit it to disable state snapshots".into(),
            ));
        }
        if let Some(Err(e)) = self.server.ops_listen.as_deref().map(parse_ops_listen) {
            return Err(crate::error::DataServerError::Config(format!(
                "[server] ops_listen {e}; omit it to serve /metrics on the public port"
            )));
        }
        // Zero would load nothing.
        let n = self.server.startup_concurrency;
        if !(1..=MAX_STARTUP_CONCURRENCY).contains(&n) {
            return Err(crate::error::DataServerError::Config(format!(
                "[server] startup_concurrency must be between 1 and \
                 {MAX_STARTUP_CONCURRENCY} (got {n}); omit it for the default of 4"
            )));
        }
        // Zero slots would stall every uncached render until its deadline.
        if let Some(n) = self.server.render_concurrency {
            if !(1..=MAX_RENDER_CONCURRENCY).contains(&n) {
                return Err(crate::error::DataServerError::Config(format!(
                    "[server] render_concurrency must be between 1 and \
                     {MAX_RENDER_CONCURRENCY} (got {n}); omit it for the default \
                     of 2x available CPUs, min 8"
                )));
            }
        }

        if let Some(total) = self.memory.as_ref().and_then(|m| m.total_mb) {
            if total < MIN_MEMORY_TOTAL_MB {
                return Err(crate::error::DataServerError::Config(format!(
                    "[memory] total_mb must be at least {MIN_MEMORY_TOTAL_MB} (got {total}); \
                     omit it to detect the total"
                )));
            }
        }
        for (key, size) in self.memory.iter().flat_map(|m| &m.caches) {
            size.validate(&format!("[memory.caches] {key}"))
                .map_err(crate::error::DataServerError::Config)?;
        }

        // [mcp]: an enabled endpoint MUST have a resolvable token. Failing
        // the load is the point — the alternative is a typo publishing an
        // unauthenticated tool surface over every collection, which nothing
        // downstream would notice.
        if let Some(mcp) = &self.mcp {
            if mcp.enabled {
                if !is_valid_env_var_name(&mcp.token_env) {
                    return Err(crate::error::DataServerError::Config(
                        "[mcp] token_env must name an environment variable, never hold the \
                         token itself"
                            .into(),
                    ));
                }
                match std::env::var(&mcp.token_env) {
                    Ok(v) if !v.trim().is_empty() => {}
                    _ => {
                        return Err(crate::error::DataServerError::Config(format!(
                            "[mcp] enabled = true but ${} is unset or empty; \
                             set it or remove [mcp] — /mcp is never served unauthenticated",
                            mcp.token_env
                        )))
                    }
                }
            }
        }

        // Validate [[parameter_defaults]] rules: a rule must be matchable
        // and name a palette (existence is checked by the server against the
        // full registry, which includes [[colormaps]]).
        for (i, rule) in self.parameter_defaults.iter().enumerate() {
            let owner = format!("[[parameter_defaults]] entry {}", i + 1);
            if rule.colormap.is_empty() {
                return Err(crate::error::DataServerError::Config(format!(
                    "{owner}: 'colormap' must not be empty"
                )));
            }
            if rule.names.iter().all(|n| n.trim().is_empty())
                && rule.contains.iter().all(|c| c.trim().is_empty())
            {
                return Err(crate::error::DataServerError::Config(format!(
                    "{owner}: at least one of 'names' or 'contains' must be non-empty"
                )));
            }
            for contour in rule.contours.iter().flatten() {
                let owner = format!("{owner} contours unit '{}'", contour.unit);
                if contour.unit.trim().is_empty() {
                    return Err(crate::error::DataServerError::Config(format!(
                        "{owner}: 'unit' must not be empty"
                    )));
                }
                validate_contour(
                    &owner,
                    contour.interval,
                    contour.base,
                    contour.color.as_deref(),
                    contour.width,
                )?;
            }
        }

        // Validate [[colormaps]]: each definition well-formed, names present
        // and unique. (Whether a name shadows a built-in is decided by the
        // server layer, which owns the palette registry.)
        let mut colormap_names: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for (i, def) in self.colormaps.iter().enumerate() {
            let owner = format!("[[colormaps]] entry {}", i + 1);
            let name = def.name.as_deref().unwrap_or("");
            if def.name.is_none() {
                return Err(crate::error::DataServerError::Config(format!(
                    "{owner}: 'name' is required in config.toml colormaps \
                     (it is only optional in colormaps_dir files)"
                )));
            }
            def.validate(&owner, name)?;
            if !colormap_names.insert(name) {
                return Err(crate::error::DataServerError::Config(format!(
                    "Duplicate colormap name '{name}' in [[colormaps]]"
                )));
            }
        }

        // Check for duplicate style_bundle IDs + validate each bundle's extras.
        let mut bundle_ids: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for bundle in &self.style_bundles {
            if bundle.id.is_empty() {
                return Err(crate::error::DataServerError::Config(
                    "Style bundle has an empty 'id' field".to_string(),
                ));
            }
            if !bundle_ids.insert(bundle.id.as_str()) {
                return Err(crate::error::DataServerError::Config(format!(
                    "Duplicate style_bundle ID '{}'",
                    bundle.id
                )));
            }
            // Extras must have non-empty, non-"default", unique names.
            // "default" is reserved for the bundle's default style; an extra
            // using that name would silently overwrite it in
            // admin::build_styles. Duplicate names within the same bundle
            // would silently overwrite each other in the same HashMap.
            let mut extra_names: std::collections::HashSet<&str> = std::collections::HashSet::new();
            for extra in &bundle.extras {
                let name = match extra.effective_name() {
                    Some(n) if !n.is_empty() => n,
                    Some(_) => {
                        return Err(crate::error::DataServerError::Config(format!(
                            "Style bundle '{}': extra has an empty 'name' field",
                            bundle.id
                        )));
                    }
                    None => {
                        return Err(crate::error::DataServerError::Config(format!(
                            "Style bundle '{}': extra needs a 'name' (or a 'colormap' \
                             reference to default the name from)",
                            bundle.id
                        )));
                    }
                };
                if name == "default" {
                    return Err(crate::error::DataServerError::Config(format!(
                        "Style bundle '{}': extra cannot be named 'default' \
                         (reserved for the bundle's default style)",
                        bundle.id
                    )));
                }
                if !extra_names.insert(name) {
                    return Err(crate::error::DataServerError::Config(format!(
                        "Style bundle '{}': duplicate extra name '{name}'",
                        bundle.id
                    )));
                }
                if extra.parameter.as_deref() == Some("") {
                    return Err(crate::error::DataServerError::Config(format!(
                        "Style bundle '{}': extra '{name}' has an empty 'parameter' field",
                        bundle.id
                    )));
                }
                validate_style_scope(
                    &format!("Style bundle '{}'", bundle.id),
                    name,
                    extra.parameter.as_deref(),
                    &extra.parameters,
                )?;
                validate_style_contour(
                    &format!("Style bundle '{}'", bundle.id),
                    name,
                    extra.contour.as_ref(),
                    extra.colormap.is_some() || !extra.color_stops.is_empty(),
                    extra.min.is_some() || extra.max.is_some(),
                )?;
            }
            // Bundle per-parameter defaults (bundles v2): non-empty, unique
            // names — duplicates would silently overwrite each other.
            let mut param_names: std::collections::HashSet<&str> = std::collections::HashSet::new();
            for p in &bundle.parameters {
                if p.name.is_empty() {
                    return Err(crate::error::DataServerError::Config(format!(
                        "Style bundle '{}': parameters entry has an empty 'name' field",
                        bundle.id
                    )));
                }
                if !param_names.insert(p.name.as_str()) {
                    return Err(crate::error::DataServerError::Config(format!(
                        "Style bundle '{}': duplicate parameters entry '{}'",
                        bundle.id, p.name
                    )));
                }
            }
        }

        // Check for duplicate collection IDs
        let mut seen: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
        for (i, collection) in self.collections.iter().enumerate() {
            if let Some(&prev) = seen.get(collection.id.as_str()) {
                return Err(crate::error::DataServerError::Config(format!(
                    "Duplicate collection ID '{}': defined at collection index {prev} and {i}",
                    collection.id
                )));
            }
            seen.insert(&collection.id, i);
        }

        // Reserve every configured GRIB family ID even if that family has no
        // data yet. A later poll must never overwrite a manually named route.
        let mut derived = std::collections::HashSet::new();
        for collection in &self.collections {
            if collection.engine_type != "grib" {
                continue;
            }
            if let Some(types) = collection
                .grib
                .as_ref()
                .and_then(|g| g.level_types.as_ref())
            {
                if types.is_empty() {
                    return Err(crate::error::DataServerError::Config(format!(
                        "Collection '{}': grib level_types must not be empty",
                        collection.id
                    )));
                }
                for family in types {
                    let id = format!("{}-{}", collection.id, family.suffix());
                    if seen.contains_key(id.as_str()) || !derived.insert(id.clone()) {
                        return Err(crate::error::DataServerError::Config(format!(
                            "Duplicate GRIB derived collection ID '{id}' (check level_types and collection IDs)"
                        )));
                    }
                }
            }
        }

        for collection in &self.collections {
            let id = &collection.id;

            if id.is_empty() {
                return Err(crate::error::DataServerError::Config(
                    "Collection has an empty 'id' field".to_string(),
                ));
            }
            if let Some(reason) = unusable_id(id) {
                return Err(crate::error::DataServerError::Config(format!(
                    "Collection {id:?}: this 'id' cannot be used: {reason}"
                )));
            }

            // Keywords must be non-empty (empty entries produce blank
            // `<Keyword/>` elements / dead `?q=` facets). Entries are already
            // trimmed by `de_trimmed_keywords` at load, so an all-whitespace
            // keyword arrives here as "" — a plain `is_empty()` check suffices.
            if collection.keywords.iter().any(|k| k.is_empty()) {
                return Err(crate::error::DataServerError::Config(format!(
                    "Collection '{id}': 'keywords' must not contain empty strings"
                )));
            }

            for (key, size) in collection.cache_sizes() {
                size.validate(key).map_err(|e| {
                    crate::error::DataServerError::Config(format!("Collection '{id}': {e}"))
                })?;
            }

            // License, when present, needs a non-empty title and an http(s) url
            // (the synthesized SPDX url is always http(s), so only an explicit
            // url can be malformed here).
            if let Some(license) = &collection.license {
                // Title is trimmed at load by `de_trimmed_string`, so an
                // all-whitespace title arrives here as "" — `is_empty()` suffices.
                if license.title.is_empty() {
                    return Err(crate::error::DataServerError::Config(format!(
                        "Collection '{id}': [collections.license] 'title' must not be empty"
                    )));
                }
                if let Some(url) = &license.url {
                    // `url` is trimmed at load by `de_trimmed_opt_string`.
                    if !(url.starts_with("http://") || url.starts_with("https://")) {
                        return Err(crate::error::DataServerError::Config(format!(
                            "Collection '{id}': [collections.license] 'url' must be an http(s) URL"
                        )));
                    }
                }
                // `type` describes `url`; the synthesized SPDX page is HTML.
                if let Some(media_type) = &license.media_type {
                    if license.url.is_none() {
                        return Err(crate::error::DataServerError::Config(format!(
                            "Collection '{id}': [collections.license] 'type' needs a 'url' to describe"
                        )));
                    }
                    if !is_media_type(media_type) {
                        return Err(crate::error::DataServerError::Config(format!(
                            "Collection '{id}': [collections.license] 'type' must be a media type \
                             such as \"text/html\" or \"application/pdf\""
                        )));
                    }
                }
            }

            if let Some(level) = collection.querydata.as_ref().and_then(|q| q.level) {
                if !level.is_finite() {
                    return Err(crate::error::DataServerError::Config(format!(
                        "Collection '{id}': [collections.querydata] 'level' must be a finite number"
                    )));
                }
            }

            if let Some(attribution) = &collection.attribution {
                if attribution.title.is_empty() {
                    return Err(crate::error::DataServerError::Config(format!(
                        "Collection '{id}': [collections.attribution] 'title' must not be empty"
                    )));
                }
                if let Some(url) = &attribution.url {
                    if !(url.starts_with("http://") || url.starts_with("https://")) {
                        return Err(crate::error::DataServerError::Config(format!(
                            "Collection '{id}': [collections.attribution] 'url' must be an \
                             http(s) URL"
                        )));
                    }
                }
            }

            // Only the engines that report u/v components derive wind: the
            // key anywhere else would read as a setting that does nothing.
            if collection.derive_wind.is_some()
                && !DERIVE_WIND_ENGINES.contains(&collection.engine_type.as_str())
            {
                return Err(crate::error::DataServerError::Config(format!(
                    "Collection '{id}': 'derive_wind' applies only to engine types {}, \
                     not '{}'",
                    DERIVE_WIND_ENGINES.join(", "),
                    collection.engine_type
                )));
            }
            if collection.derive_geopotential_height.is_some()
                && !DERIVE_GEOPOTENTIAL_HEIGHT_ENGINES.contains(&collection.engine_type.as_str())
            {
                return Err(crate::error::DataServerError::Config(format!(
                    "Collection '{id}': 'derive_geopotential_height' applies only to engine \
                     types {}, not '{}'",
                    DERIVE_GEOPOTENTIAL_HEIGHT_ENGINES.join(", "),
                    collection.engine_type
                )));
            }
            if collection.derive_humidity.is_some()
                && !DERIVE_HUMIDITY_ENGINES.contains(&collection.engine_type.as_str())
            {
                return Err(crate::error::DataServerError::Config(format!(
                    "Collection '{id}': 'derive_humidity' applies only to engine types {}, \
                     not '{}'",
                    DERIVE_HUMIDITY_ENGINES.join(", "),
                    collection.engine_type
                )));
            }
            if let Some(interval) = &collection.expected_interval {
                if !DATA_AGE_ENGINES.contains(&collection.engine_type.as_str()) {
                    return Err(crate::error::DataServerError::Config(format!(
                        "Collection '{id}': 'expected_interval' applies only to engine types \
                         {}, which report a data age, not '{}'",
                        DATA_AGE_ENGINES.join(", "),
                        collection.engine_type
                    )));
                }
                crate::datetime::parse_iso8601_duration(interval).map_err(|e| {
                    crate::error::DataServerError::Config(format!(
                        "Collection '{id}': 'expected_interval' is not a valid positive ISO \
                         8601 duration: {e}"
                    ))
                })?;
            }

            // GeoTIFF engine requires geotiff config section
            if collection.engine_type == "geotiff" && collection.geotiff.is_none() {
                return Err(crate::error::DataServerError::Config(format!(
                    "Collection '{id}': engine_type 'geotiff' requires a [collections.geotiff] config section"
                )));
            }

            // GeoTIFF poll_interval_secs must be > 0
            if let Some(geotiff) = &collection.geotiff {
                if geotiff.poll_interval_secs == 0 {
                    return Err(crate::error::DataServerError::Config(format!(
                        "Collection '{id}': poll_interval_secs must be > 0"
                    )));
                }
            }

            // GRIB engine requires grib config section
            if collection.engine_type == "grib" && collection.grib.is_none() {
                return Err(crate::error::DataServerError::Config(format!(
                    "Collection '{id}': engine_type 'grib' requires a [collections.grib] config section"
                )));
            }

            // GRIB poll_interval_secs must be > 0
            if let Some(grib) = &collection.grib {
                if grib.poll_interval_secs == 0 {
                    return Err(crate::error::DataServerError::Config(format!(
                        "Collection '{id}': grib poll_interval_secs must be > 0"
                    )));
                }
                if grib.read_ahead > MAX_GRIB_READ_AHEAD {
                    return Err(crate::error::DataServerError::Config(format!(
                        "Collection '{id}': grib read_ahead must be at most \
                         {MAX_GRIB_READ_AHEAD} steps (0 turns it off)"
                    )));
                }

                if let Some(Err(why)) = grib.files.as_ref().map(|files| grib.check_files(files)) {
                    return Err(crate::error::DataServerError::Config(format!(
                        "Collection '{id}': [grib.files] {why}"
                    )));
                }

                if let Some(wis2) = &grib.wis2 {
                    grib.check_wis2(id, wis2)?;
                }

                if let Err(why) = grib.expected_step_hours() {
                    return Err(crate::error::DataServerError::Config(format!(
                        "Collection '{id}': grib expected_steps {why}"
                    )));
                }

                // Data source: exactly one of local `data_path`, S3
                // `endpoint`+`bucket` or `[grib.azure]`. The S3 source needs
                // *both* its fields, and a remote one `prefix_pattern`
                // (date/run templating); local needs none of those.
                let has_local = grib.data_path.is_some();
                let has_s3 = grib.endpoint.is_some() || grib.bucket.is_some();
                if let Some(azure) = &grib.azure {
                    if has_local || has_s3 {
                        return Err(crate::error::DataServerError::Config(format!(
                            "Collection '{id}': [grib.azure] is mutually exclusive with \
                             'data_path' and 'endpoint'/'bucket'"
                        )));
                    }
                    azure.check().map_err(|why| {
                        crate::error::DataServerError::Config(format!(
                            "Collection '{id}': [grib.azure] {why}"
                        ))
                    })?;
                }
                let has_any_remote = has_s3 || grib.azure.is_some();
                if has_local && has_any_remote {
                    return Err(crate::error::DataServerError::Config(format!(
                        "Collection '{id}': grib 'data_path' (local) is mutually exclusive \
                         with 'endpoint'/'bucket' (S3)"
                    )));
                }
                if !has_local && !has_any_remote {
                    return Err(crate::error::DataServerError::Config(format!(
                        "Collection '{id}': grib requires 'data_path' (local), \
                         'endpoint'+'bucket' (S3) or [grib.azure]"
                    )));
                }
                if let Some(fallback) = &grib.fallback {
                    let same = fallback.endpoint == grib.endpoint
                        && fallback.bucket == grib.bucket
                        && fallback.azure == grib.azure;
                    let why = if has_local {
                        Err("needs a remote source to fall back from, not 'data_path'".into())
                    } else if same {
                        Err("names the source it falls back from".into())
                    } else {
                        fallback.check()
                    };
                    why.map_err(|why| {
                        crate::error::DataServerError::Config(format!(
                            "Collection '{id}': [grib.fallback] {why}"
                        ))
                    })?;
                }
                if has_any_remote {
                    // Partial remote config (one of endpoint/bucket) is invalid.
                    if has_s3 && (grib.endpoint.is_none() || grib.bucket.is_none()) {
                        return Err(crate::error::DataServerError::Config(format!(
                            "Collection '{id}': remote grib requires both 'endpoint' and 'bucket'"
                        )));
                    }
                    if grib.prefix_pattern.is_none() {
                        return Err(crate::error::DataServerError::Config(format!(
                            "Collection '{id}': remote grib requires 'prefix_pattern'"
                        )));
                    }
                }

                // Validate index_format
                if let Some(fmt) = grib.index_format.as_deref() {
                    if fmt != "ecmwf-json" && fmt != "wgrib2" {
                        return Err(crate::error::DataServerError::Config(format!(
                            "Collection '{id}': invalid grib index_format '{fmt}', \
                             expected 'ecmwf-json' or 'wgrib2'"
                        )));
                    }
                }
            }

            // Nowcast engine requires nowcast config section (and vice versa).
            if collection.engine_type == "nowcast" && collection.nowcast.is_none() {
                return Err(crate::error::DataServerError::Config(format!(
                    "Collection '{id}': engine_type 'nowcast' requires a [collections.nowcast] config section"
                )));
            }
            if collection.nowcast.is_some() && collection.engine_type != "nowcast" {
                return Err(crate::error::DataServerError::Config(format!(
                    "Collection '{id}': [collections.nowcast] is set but engine_type is '{}'",
                    collection.engine_type
                )));
            }
            if let Some(nowcast) = &collection.nowcast {
                if nowcast.source.trim().is_empty() {
                    return Err(crate::error::DataServerError::Config(format!(
                        "Collection '{id}': [collections.nowcast].source must be a collection id"
                    )));
                }
                if nowcast.source == collection.id {
                    return Err(crate::error::DataServerError::Config(format!(
                        "Collection '{id}': nowcast source cannot be the collection itself"
                    )));
                }
            }

            // Period engine requires its config section (and vice versa).
            if collection.engine_type == "period" && collection.period.is_none() {
                return Err(crate::error::DataServerError::Config(format!(
                    "Collection '{id}': engine_type 'period' requires a [collections.period] \
                     config section"
                )));
            }
            if collection.period.is_some() && collection.engine_type != "period" {
                return Err(crate::error::DataServerError::Config(format!(
                    "Collection '{id}': [collections.period] is set but engine_type is '{}'",
                    collection.engine_type
                )));
            }
            if let Some(period) = &collection.period {
                if period.source.trim().is_empty() {
                    return Err(crate::error::DataServerError::Config(format!(
                        "Collection '{id}': [collections.period].source must be a collection id"
                    )));
                }
                if period.source == collection.id {
                    return Err(crate::error::DataServerError::Config(format!(
                        "Collection '{id}': period source cannot be the collection itself"
                    )));
                }
            }

            // Station-grid engine requires its config section (and vice versa).
            if collection.engine_type == "station-grid" && collection.station_grid.is_none() {
                return Err(crate::error::DataServerError::Config(format!(
                    "Collection '{id}': engine_type 'station-grid' requires a \
                     [collections.station_grid] config section"
                )));
            }
            if collection.station_grid.is_some() && collection.engine_type != "station-grid" {
                return Err(crate::error::DataServerError::Config(format!(
                    "Collection '{id}': [collections.station_grid] is set but engine_type is '{}'",
                    collection.engine_type
                )));
            }
            if let Some(grid) = &collection.station_grid {
                if grid.source.trim().is_empty() {
                    return Err(crate::error::DataServerError::Config(format!(
                        "Collection '{id}': [collections.station_grid].source must be a \
                         collection id"
                    )));
                }
                if grid.source == collection.id {
                    return Err(crate::error::DataServerError::Config(format!(
                        "Collection '{id}': station_grid source cannot be the collection itself"
                    )));
                }
                for (key, value) in [
                    ("elevation_source", &grid.elevation_source),
                    ("land_mask_source", &grid.land_mask_source),
                ] {
                    match value.as_deref().map(str::trim) {
                        Some("") => {
                            return Err(crate::error::DataServerError::Config(format!(
                                "Collection '{id}': [collections.station_grid].{key} must be a \
                                 collection id"
                            )))
                        }
                        Some(other) if other == collection.id => {
                            return Err(crate::error::DataServerError::Config(format!(
                                "Collection '{id}': station_grid {key} cannot be the collection \
                                 itself"
                            )))
                        }
                        _ => {}
                    }
                }
            }

            // Zarr engine requires zarr config section.
            if collection.engine_type == "zarr" && collection.zarr.is_none() {
                return Err(crate::error::DataServerError::Config(format!(
                    "Collection '{id}': engine_type 'zarr' requires a [collections.zarr] config section"
                )));
            }
            if collection.zarr.is_some() && collection.engine_type != "zarr" {
                return Err(crate::error::DataServerError::Config(format!(
                    "Collection '{id}': [collections.zarr] is set but engine_type is '{}'",
                    collection.engine_type
                )));
            }
            if let Some(zarr) = &collection.zarr {
                if zarr.poll_interval_secs == 0 {
                    return Err(crate::error::DataServerError::Config(format!(
                        "Collection '{id}': zarr poll_interval_secs must be > 0"
                    )));
                }

                // Data source: exactly one of local `data_path` or S3
                // `endpoint`+`bucket`. The remote source needs both S3 fields
                // plus `path` (the store location within the bucket).
                let has_local = zarr.data_path.is_some();
                let has_any_remote = zarr.endpoint.is_some() || zarr.bucket.is_some();
                if has_local && has_any_remote {
                    return Err(crate::error::DataServerError::Config(format!(
                        "Collection '{id}': zarr 'data_path' (local) is mutually exclusive \
                         with 'endpoint'/'bucket' (S3)"
                    )));
                }
                if !has_local && !has_any_remote {
                    return Err(crate::error::DataServerError::Config(format!(
                        "Collection '{id}': zarr requires either 'data_path' (local) or \
                         'endpoint'+'bucket' (S3)"
                    )));
                }
                if has_any_remote {
                    if zarr.endpoint.is_none() || zarr.bucket.is_none() {
                        return Err(crate::error::DataServerError::Config(format!(
                            "Collection '{id}': remote zarr requires both 'endpoint' and 'bucket'"
                        )));
                    }
                    if zarr.path.is_none() {
                        return Err(crate::error::DataServerError::Config(format!(
                            "Collection '{id}': remote zarr (endpoint+bucket) requires 'path'"
                        )));
                    }
                }

                if let Some(v) = zarr.zarr_version {
                    if v != 2 && v != 3 {
                        return Err(crate::error::DataServerError::Config(format!(
                            "Collection '{id}': invalid zarr_version {v}, expected 2 or 3"
                        )));
                    }
                }

                // `path` is joined onto the source root; a root, a drive or a
                // `..` would silently escape it (`PathBuf::join` discards the
                // base on an absolute child), so reject those at load, by
                // one rule on every platform.
                if let Some(p) = &zarr.path {
                    if zarr_path_escapes_its_root(p) {
                        return Err(crate::error::DataServerError::Config(format!(
                            "Collection '{id}': zarr 'path' must be a relative path without \
                             a leading '/' or '\\', a drive or '..' components"
                        )));
                    }
                }

                // Icechunk: at most one version selector (branch/tag/snapshot).
                if let Some(ic) = &zarr.icechunk {
                    let selectors = [ic.branch.is_some(), ic.tag.is_some(), ic.snapshot.is_some()]
                        .iter()
                        .filter(|&&s| s)
                        .count();
                    if selectors > 1 {
                        return Err(crate::error::DataServerError::Config(format!(
                            "Collection '{id}': zarr icechunk takes at most one of \
                             'branch'/'tag'/'snapshot'"
                        )));
                    }
                    // An empty selector would pass the count check but fail
                    // opaquely at runtime — reject it at load.
                    if [&ic.branch, &ic.tag, &ic.snapshot]
                        .iter()
                        .any(|s| s.as_deref().is_some_and(str::is_empty))
                    {
                        return Err(crate::error::DataServerError::Config(format!(
                            "Collection '{id}': zarr icechunk 'branch'/'tag'/'snapshot' must not \
                             be empty"
                        )));
                    }
                }
            }

            // PostGIS engine: requires [postgis] section + parameters + valid shape.
            if collection.engine_type == "postgis" {
                let postgis = collection.postgis.as_ref().ok_or_else(|| {
                    crate::error::DataServerError::Config(format!(
                        "Collection '{id}': engine_type 'postgis' requires a [collections.postgis] config section"
                    ))
                })?;
                validate_postgis(id, postgis)?;
                // The events shape serves EDR, Features (one feature per
                // event, #503) and the raster map APIs (#504 age-colored
                // strike layer; its `tiles` are that layer's raster tiles,
                // never vector tiles). Station shapes serve every API: their
                // map layers draw each station as a marker coloured by its
                // latest value (#1063).
                if postgis.observations.shape == "events" {
                    if let Some(api) = collection.apis.iter().find(|a| {
                        !matches!(a.as_str(), "edr" | "features" | "wms" | "maps" | "tiles")
                    }) {
                        return Err(crate::error::DataServerError::Config(format!(
                            "Collection '{id}': apis entry '{api}' is not supported for observations.shape 'events' (edr/features/wms/maps/tiles)"
                        )));
                    }
                } else if postgis.map.is_some() {
                    require_map_api(id, "postgis.map", &collection.apis)?;
                }
            } else if collection.postgis.is_some() {
                return Err(crate::error::DataServerError::Config(format!(
                    "Collection '{id}': [collections.postgis] is set but engine_type is '{}'",
                    collection.engine_type
                )));
            }

            // CAP engine: requires [cap] section; source is data_path XOR feed_url.
            if collection.engine_type == "cap" && collection.cap.is_none() {
                return Err(crate::error::DataServerError::Config(format!(
                    "Collection '{id}': engine_type 'cap' requires a [collections.cap] config section"
                )));
            }
            if collection.cap.is_some() && collection.engine_type != "cap" {
                return Err(crate::error::DataServerError::Config(format!(
                    "Collection '{id}': [collections.cap] is set but engine_type is '{}'",
                    collection.engine_type
                )));
            }
            if let Some(cap) = &collection.cap {
                if cap.poll_interval_secs == 0 {
                    return Err(crate::error::DataServerError::Config(format!(
                        "Collection '{id}': cap poll_interval_secs must be > 0"
                    )));
                }

                // Data source: exactly one of local `data_path`, `feed_url` or a
                // `[cap.wis2]` subscription (mirrors the geotiff/grib/zarr
                // local-vs-remote mutual exclusion).
                let has_local = cap.data_path.is_some();
                let has_feed = cap.feed_url.is_some();
                let has_wis2 = cap.wis2.is_some();
                let sources = [has_local, has_feed, has_wis2]
                    .iter()
                    .filter(|b| **b)
                    .count();
                if sources > 1 {
                    return Err(crate::error::DataServerError::Config(format!(
                        "Collection '{id}': cap 'data_path' (local), 'feed_url' and \
                         '[cap.wis2]' are mutually exclusive"
                    )));
                }
                if sources == 0 {
                    return Err(crate::error::DataServerError::Config(format!(
                        "Collection '{id}': cap requires one of 'data_path' (local), \
                         'feed_url' or a [cap.wis2] section"
                    )));
                }
                if let Some(wis2) = &cap.wis2 {
                    validate_wis2(id, "cap.wis2", wis2)?;
                    // In WIS2 mode `poll_interval_secs` is the forced-rebuild
                    // cadence, which must not undercut the dirty-rebuild floor.
                    if cap.poll_interval_secs < CAP_WIS2_MIN_POLL_INTERVAL_SECS {
                        return Err(crate::error::DataServerError::Config(format!(
                            "Collection '{id}': cap poll_interval_secs must be >= \
                             {CAP_WIS2_MIN_POLL_INTERVAL_SECS} with [cap.wis2] (the catalog \
                             rebuild floor)"
                        )));
                    }
                }
                crate::datetime::parse_iso8601_duration(&cap.retention_grace).map_err(|e| {
                    crate::error::DataServerError::Config(format!(
                        "Collection '{id}': cap 'retention_grace' is not a valid positive ISO \
                         8601 duration: {e}"
                    ))
                })?;
                if cap.max_alerts == 0 {
                    return Err(crate::error::DataServerError::Config(format!(
                        "Collection '{id}': cap 'max_alerts' must be > 0"
                    )));
                }
                if let Some(url) = &cap.feed_url {
                    if !(url.starts_with("http://") || url.starts_with("https://")) {
                        return Err(crate::error::DataServerError::Config(format!(
                            "Collection '{id}': cap 'feed_url' must be an http(s) URL"
                        )));
                    }
                }

                // feed_allowlist entries (SSRF prefixes) must be http(s) and are
                // meaningless without a feed source.
                if !cap.feed_allowlist.is_empty() && cap.feed_url.is_none() {
                    return Err(crate::error::DataServerError::Config(format!(
                        "Collection '{id}': cap 'feed_allowlist' requires 'feed_url'"
                    )));
                }
                for prefix in &cap.feed_allowlist {
                    if !(prefix.starts_with("http://") || prefix.starts_with("https://")) {
                        return Err(crate::error::DataServerError::Config(format!(
                            "Collection '{id}': cap 'feed_allowlist' entries must be http(s) URL \
                             prefixes"
                        )));
                    }
                    // Require a trailing '/' so a prefix can't widen unexpectedly:
                    // `https://cdn/cap` would also admit `https://cdn/cap-staging/…`,
                    // letting a feed reach adjacent paths on a trusted host.
                    if !prefix.ends_with('/') {
                        return Err(crate::error::DataServerError::Config(format!(
                            "Collection '{id}': cap 'feed_allowlist' entry '{}' must end \
                             with '/' (a path prefix) to avoid unintended prefix widening",
                            crate::redact::url(prefix)
                        )));
                    }
                }

                // `language`, when present, must be a non-empty tag (trimmed at
                // load, so an all-whitespace value arrives here as "").
                if cap.language.as_deref() == Some("") {
                    return Err(crate::error::DataServerError::Config(format!(
                        "Collection '{id}': cap 'language' must not be empty"
                    )));
                }

                // Each status filter entry must be non-empty (a blank entry can
                // never match a CAP `<status>` and is almost certainly a typo).
                if cap.status_filter.iter().any(|s| s.trim().is_empty()) {
                    return Err(crate::error::DataServerError::Config(format!(
                        "Collection '{id}': cap 'status_filter' must not contain empty strings"
                    )));
                }

                // `default_ttl`, when present, must be a positive ISO 8601 duration.
                if let Some(ttl) = &cap.default_ttl {
                    crate::datetime::parse_iso8601_duration(ttl).map_err(|e| {
                        crate::error::DataServerError::Config(format!(
                            "Collection '{id}': cap 'default_ttl' is not a valid positive ISO 8601 \
                             duration: {e}"
                        ))
                    })?;
                }

                // A circle needs at least a triangle to have area.
                if cap.circle_segments < 3 {
                    return Err(crate::error::DataServerError::Config(format!(
                        "Collection '{id}': cap 'circle_segments' must be >= 3"
                    )));
                }

                // The geocode lookup property must be non-empty (it names the
                // GeoJSON property holding the zone code).
                if cap.geocode_geometry.is_some() && cap.geocode_property.trim().is_empty() {
                    return Err(crate::error::DataServerError::Config(format!(
                        "Collection '{id}': cap 'geocode_property' must not be empty"
                    )));
                }
                if cap.geocode_value_name.as_deref() == Some("") {
                    return Err(crate::error::DataServerError::Config(format!(
                        "Collection '{id}': cap 'geocode_value_name' must not be empty"
                    )));
                }
            }

            // BUFR engine requires bufr config section, and vice versa.
            if collection.engine_type == "bufr" && collection.bufr.is_none() {
                return Err(crate::error::DataServerError::Config(format!(
                    "Collection '{id}': engine_type 'bufr' requires a [collections.bufr] config section"
                )));
            }
            if collection.bufr.is_some() && collection.engine_type != "bufr" {
                return Err(crate::error::DataServerError::Config(format!(
                    "Collection '{id}': [collections.bufr] is set but engine_type is '{}'",
                    collection.engine_type
                )));
            }
            if let Some(bufr) = &collection.bufr {
                validate_bufr(id, bufr)?;
                if bufr.map.is_some() {
                    require_map_api(id, "bufr.map", &collection.apis)?;
                }
            }

            // CSV options (#1204): only on a CSV collection, and a `[csv.map]`
            // needs a map API to read it.
            if collection.csv.is_some() && collection.engine_type != "csv" {
                return Err(crate::error::DataServerError::Config(format!(
                    "Collection '{id}': [collections.csv] is set but engine_type is '{}'",
                    collection.engine_type
                )));
            }
            if let Some(map) = collection.csv.as_ref().and_then(|c| c.map.as_ref()) {
                validate_station_map(id, "csv.map", map)?;
                require_map_api(id, "csv.map", &collection.apis)?;
            }

            // Satellite engine requires its config section, and vice versa.
            if collection.engine_type == "satellite" && collection.satellite.is_none() {
                return Err(crate::error::DataServerError::Config(format!(
                    "Collection '{id}': engine_type 'satellite' requires a [collections.satellite] config section"
                )));
            }
            if collection.satellite.is_some() && collection.engine_type != "satellite" {
                return Err(crate::error::DataServerError::Config(format!(
                    "Collection '{id}': [collections.satellite] is set but engine_type is '{}'",
                    collection.engine_type
                )));
            }
            if let Some(satellite) = &collection.satellite {
                validate_satellite(id, satellite)?;
            }

            // NetCDF engine requires its config section, and vice versa.
            if collection.engine_type == "netcdf" && collection.netcdf.is_none() {
                return Err(crate::error::DataServerError::Config(format!(
                    "Collection '{id}': engine_type 'netcdf' requires a [collections.netcdf] config section"
                )));
            }
            if collection.netcdf.is_some() && collection.engine_type != "netcdf" {
                return Err(crate::error::DataServerError::Config(format!(
                    "Collection '{id}': [collections.netcdf] is set but engine_type is '{}'",
                    collection.engine_type
                )));
            }
            if let Some(netcdf) = &collection.netcdf {
                validate_netcdf(id, netcdf)?;
            }

            // style_bundle: reference must resolve. Inline [wms] fields are
            // ALLOWED next to a bundle since bundles v2 — they merge
            // slot-wise, inline winning per slot (see
            // ds_render::StyleContext), so a collection can e.g. bind a
            // shared bundle and override only min/max or one parameter.
            if let Some(wms) = &collection.wms {
                // Same rules as bundle extras: a [[wms.styles]] entry needs
                // a non-empty effective name (explicit or derived from its
                // colormap), may not be called "default", and effective
                // names must be unique — with names defaulting from the
                // colormap, two unnamed entries referencing the same palette
                // (e.g. at different ranges) would otherwise silently
                // overwrite each other; give at least one an explicit name.
                let mut style_names: std::collections::HashSet<&str> =
                    std::collections::HashSet::new();
                for style in &wms.styles {
                    let name = match style.effective_name() {
                        Some(n) if !n.is_empty() => n,
                        _ => {
                            return Err(crate::error::DataServerError::Config(format!(
                                "Collection '{id}': [[wms.styles]] entry needs a 'name' \
                                 (or a 'colormap' reference to default the name from)"
                            )));
                        }
                    };
                    if name == "default" {
                        return Err(crate::error::DataServerError::Config(format!(
                            "Collection '{id}': [[wms.styles]] entry cannot be named \
                             'default' (reserved for the collection's default style)"
                        )));
                    }
                    if !style_names.insert(name) {
                        return Err(crate::error::DataServerError::Config(format!(
                            "Collection '{id}': duplicate [[wms.styles]] name '{name}' \
                             (set an explicit 'name' when reusing a colormap)"
                        )));
                    }
                    validate_style_scope(
                        &format!("Collection '{id}'"),
                        name,
                        style.parameter.as_deref(),
                        &style.parameters,
                    )?;
                    validate_style_contour(
                        &format!("Collection '{id}'"),
                        name,
                        style.contour.as_ref(),
                        style.colormap.is_some() || !style.color_stops.is_empty(),
                        style.min.is_some() || style.max.is_some(),
                    )?;
                }
                if let Some(bundle_ref) = &wms.style_bundle {
                    if !bundle_ids.contains(bundle_ref.as_str()) {
                        return Err(crate::error::DataServerError::Config(format!(
                            "Collection '{id}': style_bundle '{bundle_ref}' is not defined \
                             in [[style_bundles]]"
                        )));
                    }
                }
                // 1–99 lossy, 100 lossless; 0 has no meaning.
                if let Some(quality) = wms.webp_quality {
                    if !(1..=100).contains(&quality) {
                        return Err(crate::error::DataServerError::Config(format!(
                            "Collection '{id}': [wms] webp_quality must be an integer \
                             from 1 to 100 (100 = lossless), got {quality}"
                        )));
                    }
                }
            }
        }

        Ok(())
    }
}

/// Why no API can serve a collection of this non-empty id, whatever its
/// links encode (#1534); `None` for an id that works.
fn unusable_id(id: &str) -> Option<&'static str> {
    if id.contains('/') {
        // `LAYERS=a/b` is parameter `b` of collection `a`, and so is the
        // style layer `a/b`; many proxies split a path at `%2F` too.
        Some("'/' separates a collection from its parameter in a layer name")
    } else if id.chars().any(char::is_control) {
        // XML 1.0 has no form for most of them: one such id would make the
        // whole WMS capabilities document unreadable.
        Some("it has a control character")
    } else if id == "." || id == ".." {
        // Clients resolve the dot segment away, `%2E` included.
        Some("a URL path cannot name it")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    /// The security invariant the MCP work rests on: an enabled endpoint
    /// without a resolvable token must fail the load, so a typo cannot
    /// publish an unauthenticated tool surface over every collection.
    ///
    /// Serialized, because it mutates process-wide env.
    #[test]
    fn mcp_enabled_without_a_token_fails_validation() {
        use std::sync::Mutex;
        static ENV_LOCK: Mutex<()> = Mutex::new(());
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        let cfg = |var: &str| ServerConfig {
            mcp: Some(McpConfig {
                enabled: true,
                token_env: var.to_string(),
                rate_limit_per_min: 60,
                allowed_hosts: Vec::new(),
            }),
            ..ServerConfig::default_for_auto()
        };

        let var = "MC_TEST_TOKEN_VALIDATE";
        std::env::remove_var(var);
        let err = cfg(var).validate().expect_err("unset token must fail");
        assert!(err.to_string().contains(var), "error should name it: {err}");

        // Whitespace-only is not a token either.
        std::env::set_var(var, "   ");
        assert!(cfg(var).validate().is_err(), "blank token must fail");

        std::env::set_var(var, "an-actual-token");
        assert!(cfg(var).validate().is_ok(), "a real token loads");

        // Disabled needs no token at all.
        std::env::remove_var(var);
        let mut disabled = cfg(var);
        disabled.mcp.as_mut().unwrap().enabled = false;
        assert!(disabled.validate().is_ok());

        // An empty token_env is rejected regardless.
        let mut blank = cfg(var);
        blank.mcp.as_mut().unwrap().token_env = "  ".into();
        assert!(blank.validate().is_err());
        std::env::remove_var(var);
    }

    use super::*;
    use std::fs;
    use tempfile::TempDir;

    /// The documented default, built from the shared partial-upload
    /// suffixes so the two cannot drift (#1009).
    #[test]
    fn default_exclude_patterns_are_the_partial_suffixes() {
        assert_eq!(default_exclude_patterns(), ["*.tmp", "*.part"]);
    }

    #[test]
    fn default_for_auto_is_loopback_and_empty() {
        let cfg = ServerConfig::default_for_auto();
        assert_eq!(cfg.server.host, "127.0.0.1");
        assert_eq!(cfg.server.port, 8000);
        assert!(cfg.server.base_url.is_none());
        assert!(!cfg.server.watch_collections_dir);
        assert!(cfg.collections.is_empty());
        assert!(cfg.style_bundles.is_empty());
        // No BASE_URL env in the test process => derived from host:port.
        // (Guard against a stray env var in the harness.)
        if std::env::var("BASE_URL").is_err() {
            assert_eq!(cfg.server.base_url(), "http://127.0.0.1:8000");
        }
    }

    fn minimal_collection_toml(id: &str) -> String {
        format!(
            r#"
id = "{id}"
title = "Test"
description = "Test collection"
"#
        )
    }

    fn write_config(dir: &std::path::Path, name: &str, content: &str) -> std::path::PathBuf {
        let path = dir.join(name);
        fs::write(&path, content).unwrap();
        path
    }

    #[test]
    fn keywords_and_license_parse_from_toml() {
        let toml = r#"
id = "radar"
title = "Radar"
description = "d"
keywords = ["radar", "  precipitation  ", "Finland", "radar"]

[license]
title = "  CC-BY 4.0  "
url = "https://creativecommons.org/licenses/by/4.0/"
"#;
        let c: CollectionConfig = toml::from_str(toml).unwrap();
        // Keywords are trimmed and de-duplicated (the second "radar" is dropped);
        // the license title is trimmed too.
        assert_eq!(c.keywords, ["radar", "precipitation", "Finland"]);
        let lic = c.license.expect("license present");
        assert_eq!(lic.title, "CC-BY 4.0");
        assert_eq!(
            lic.resolved_url().as_deref(),
            Some("https://creativecommons.org/licenses/by/4.0/")
        );
        // No `type`: the link says text/html.
        assert_eq!(lic.media_type, None);
        assert_eq!(lic.link_type(), "text/html");
    }

    /// `type` names what the license `url` serves (TOML `type`, trimmed);
    /// without it the link type is `text/html`, which the synthesized SPDX
    /// page always is.
    #[test]
    fn license_type_parses_and_defaults_to_html() {
        let lic: LicenseConfig = toml::from_str(
            "title = \"X\"\nurl = \"https://example.com/lic.pdf\"\ntype = \" application/pdf \"",
        )
        .unwrap();
        assert_eq!(lic.media_type.as_deref(), Some("application/pdf"));
        assert_eq!(lic.link_type(), "application/pdf");
        let spdx: LicenseConfig = toml::from_str("title = \"CC-BY-4.0\"").unwrap();
        assert_eq!(spdx.link_type(), "text/html");
    }

    #[test]
    fn keywords_and_license_default_absent() {
        let c: CollectionConfig =
            toml::from_str("id=\"x\"\ntitle=\"t\"\ndescription=\"d\"\n").unwrap();
        assert!(c.keywords.is_empty());
        assert!(c.license.is_none());
    }

    #[test]
    fn license_url_synthesized_from_spdx_id() {
        let lic = LicenseConfig {
            title: "Apache-2.0".into(),
            url: None,
            media_type: None,
        };
        assert_eq!(
            lic.resolved_url().as_deref(),
            Some("https://spdx.org/licenses/Apache-2.0.html")
        );
        assert_eq!(
            lic.card_link(),
            Some((
                "Apache-2.0".to_string(),
                "https://spdx.org/licenses/Apache-2.0.html".to_string()
            ))
        );
    }

    #[test]
    fn license_url_is_trimmed() {
        // A stray space in the TOML value must not leak into the stored field
        // or the emitted href — trimming happens at load (de_trimmed_opt_string).
        let lic: LicenseConfig =
            toml::from_str("title = \"X\"\nurl = \"  https://example.com/lic  \"").unwrap();
        assert_eq!(lic.url.as_deref(), Some("https://example.com/lic"));
        assert_eq!(
            lic.resolved_url().as_deref(),
            Some("https://example.com/lic")
        );
    }

    #[test]
    fn license_freetext_without_url_has_no_link_but_keeps_label() {
        // A free-text name (spaces) is not a plausible SPDX id, so no URL is
        // synthesized: the JSON `rel="license"` link is omitted (card_link →
        // None), but the display label keeps the name (card_label → (name, None))
        // so HTML/WMS can still show it.
        let lic = LicenseConfig {
            title: "All rights reserved".into(),
            url: None,
            media_type: None,
        };
        assert_eq!(lic.resolved_url(), None);
        assert_eq!(lic.card_link(), None);
        assert_eq!(lic.card_label(), ("All rights reserved".to_string(), None));
    }

    fn collection_with(extra: &str) -> ServerConfig {
        let toml = format!(
            "[server]\nhost=\"127.0.0.1\"\nport=8000\n\n\
             [[collections]]\nid=\"c\"\ntitle=\"t\"\ndescription=\"d\"\n{extra}"
        );
        toml::from_str(&toml).unwrap()
    }

    fn grib_collection(grib_body: &str) -> ServerConfig {
        collection_with(&format!(
            "engine_type = \"grib\"\n[collections.grib]\n{grib_body}"
        ))
    }

    fn cap_collection(cap_body: &str) -> ServerConfig {
        collection_with(&format!(
            "engine_type = \"cap\"\napis = [\"features\", \"wms\"]\n\
             [collections.cap]\n{cap_body}"
        ))
    }

    #[test]
    fn cap_wis2_mode_validates_and_is_exclusive() {
        let ok = cap_collection(
            "[collections.cap.wis2]\ntopics = [\"cache/a/wis2/eu-eumetnet-warnings/data/core/weather/advisories-warnings\"]\n",
        );
        assert!(ok.validate().is_ok(), "{:?}", ok.validate());
        let cap = ok.collections[0].cap.as_ref().unwrap();
        assert_eq!(cap.retention_grace, "PT1H");
        assert_eq!(cap.max_alerts, 10_000);
        assert!(cap.geometry_links);
        assert!(!cap.bbox_fallback);
        assert_eq!(cap.wis2.as_ref().unwrap().username, "everyone");
        // Exclusive with the other two sources.
        assert!(cap_collection(
            "data_path = \"x\"\n[collections.cap.wis2]\ntopics = [\"cache/a\"]\n"
        )
        .validate()
        .is_err());
        assert!(cap_collection(
            "feed_url = \"https://f/\"\n[collections.cap.wis2]\ntopics = [\"cache/a\"]\n"
        )
        .validate()
        .is_err());
        // Inner wis2 validation and the wis2-mode knobs are enforced.
        assert!(cap_collection("[collections.cap.wis2]\ntopics = []\n")
            .validate()
            .is_err());
        assert!(cap_collection(
            "retention_grace = \"soon\"\n[collections.cap.wis2]\ntopics = [\"cache/a\"]\n"
        )
        .validate()
        .is_err());
        assert!(
            cap_collection("max_alerts = 0\n[collections.cap.wis2]\ntopics = [\"cache/a\"]\n")
                .validate()
                .is_err()
        );
        // The forced-rebuild cadence may not undercut the dirty-rebuild floor
        // (only in WIS2 mode — a 1 s feed poll is still allowed).
        let fast = cap_collection(
            "poll_interval_secs = 4\n[collections.cap.wis2]\ntopics = [\"cache/a\"]\n",
        );
        let err = fast.validate().unwrap_err().to_string();
        assert!(err.contains("poll_interval_secs must be >= 5"), "{err}");
        assert!(cap_collection(
            "poll_interval_secs = 5\n[collections.cap.wis2]\ntopics = [\"cache/a\"]\n"
        )
        .validate()
        .is_ok());
        assert!(
            cap_collection("poll_interval_secs = 1\nfeed_url = \"https://f/\"\n")
                .validate()
                .is_ok()
        );
    }

    fn bufr_collection(body: &str) -> ServerConfig {
        collection_with(&format!(
            "engine_type = \"bufr\"\napis = [\"edr\", \"features\"]\n[collections.bufr]\n{body}"
        ))
    }

    #[test]
    fn bufr_section_pairs_with_engine_type() {
        assert!(collection_with("[collections.bufr]\ndata_path = \"x\"\n")
            .validate()
            .is_err());
        assert!(
            collection_with("engine_type = \"bufr\"\napis = [\"edr\"]\n")
                .validate()
                .is_err()
        );
    }

    #[test]
    fn bufr_defaults_and_source_exclusivity() {
        let ok = bufr_collection("data_path = \"testdata/bufr-synop\"\n");
        assert!(ok.validate().is_ok(), "{:?}", ok.validate());
        let b = ok.collections[0].bufr.as_ref().unwrap();
        assert_eq!(b.poll_interval_secs, 60);
        assert_eq!(b.retention, "PT24H");
        assert_eq!(b.max_stations, 50_000);
        assert_eq!(b.stale_after, "PT2H");
        assert_eq!(b.position_radius_km, 25.0);
        assert!(b.builtin_parameters);
        assert!(b.parameters.is_empty());
        let wis2 = bufr_collection("[collections.bufr.wis2]\ntopics = [\"cache/a/wis2/se-smhi/data/core/weather/surface-based-observations/synop\"]\n");
        assert!(wis2.validate().is_ok(), "{:?}", wis2.validate());
        assert!(bufr_collection("").validate().is_err());
        assert!(bufr_collection(
            "data_path = \"x\"\n[collections.bufr.wis2]\ntopics = [\"cache/a\"]\n"
        )
        .validate()
        .is_err());
        assert!(bufr_collection("[collections.bufr.wis2]\ntopics = []\n")
            .validate()
            .is_err());
    }

    /// `warmup` is honoured by both WIS2 engines (#1002): a BUFR collection
    /// accepts a valid one and rejects a malformed one like CAP does.
    #[test]
    fn bufr_wis2_accepts_warmup() {
        let cfg =
            bufr_collection("[collections.bufr.wis2]\ntopics = [\"cache/a\"]\nwarmup = \"PT1H\"\n");
        assert!(cfg.validate().is_ok(), "{:?}", cfg.validate());
        let err =
            bufr_collection("[collections.bufr.wis2]\ntopics = [\"cache/a\"]\nwarmup = \"1h\"\n")
                .validate()
                .unwrap_err()
                .to_string();
        assert!(
            err.contains("[bufr.wis2].warmup is not a valid positive ISO 8601 duration"),
            "{err}"
        );
    }

    #[test]
    fn bufr_field_validation() {
        let bad = |body: &str| {
            bufr_collection(&format!("data_path = \"x\"\n{body}"))
                .validate()
                .is_err()
        };
        assert!(bad("poll_interval_secs = 0\n"));
        assert!(bad("retention = \"1d\"\n"));
        assert!(bad("stale_after = \"soon\"\n"));
        assert!(bad("max_stations = 0\n"));
        assert!(bad("position_radius_km = 0\n"));
        assert!(bad("builtin_parameters = false\n"));
        assert!(bad("[[collections.bufr.parameters]]\nname = \"Bad Name\"\ndescriptors = [\"012101\"]\nunit = \"K\"\n"));
        assert!(bad(
            "[[collections.bufr.parameters]]\nname = \"t\"\ndescriptors = []\nunit = \"K\"\n"
        ));
        assert!(bad("[[collections.bufr.parameters]]\nname = \"t\"\ndescriptors = [\"12101\"]\nunit = \"K\"\n"));
        assert!(bad("[[collections.bufr.parameters]]\nname = \"t\"\ndescriptors = [\"112101\"]\nunit = \"K\"\n"));
        assert!(bad("[[collections.bufr.parameters]]\nname = \"t\"\ndescriptors = [\"012101\"]\nunit = \"\"\n"));
        assert!(bad("[[collections.bufr.parameters]]\nname = \"t\"\ndescriptors = [\"012101\"]\nunit = \"K\"\nperiod_hours = -1\n"));
        assert!(bad("[[collections.bufr.parameters]]\nname = \"t\"\ndescriptors = [\"012101\"]\nunit = \"K\"\n[[collections.bufr.parameters]]\nname = \"t\"\ndescriptors = [\"012103\"]\nunit = \"K\"\n"));
        let ok = bufr_collection(
            "data_path = \"x\"\nbuiltin_parameters = false\n[[collections.bufr.parameters]]\nname = \"rain_1h\"\ndescriptors = [\"013011\"]\nunit = \"kg m-2\"\nperiod_hours = 1\nlabel = \"Rain (1 h)\"\n",
        );
        assert!(ok.validate().is_ok(), "{:?}", ok.validate());
    }

    #[test]
    fn cap_local_data_path_validates() {
        let cfg = cap_collection("data_path = \"testdata/cap\"\n");
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn cap_feed_url_validates() {
        let cfg = cap_collection("feed_url = \"https://example.org/feed.atom\"\n");
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn cap_rejects_both_sources() {
        let cfg = cap_collection("data_path = \"x\"\nfeed_url = \"https://e/f\"\n");
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn cap_rejects_no_source() {
        let cfg = cap_collection("language = \"en\"\n");
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn cap_rejects_non_http_feed() {
        let cfg = cap_collection("feed_url = \"ftp://e/f\"\n");
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn cap_feed_allowlist_validates_and_requires_feed() {
        // Valid http(s) prefixes alongside a feed.
        let ok = cap_collection(
            "feed_url = \"https://e/f\"\nfeed_allowlist = [\"https://cdn.example/cap/\"]\n",
        );
        assert!(ok.validate().is_ok());
        // Non-http prefix rejected.
        let bad = cap_collection("feed_url = \"https://e/f\"\nfeed_allowlist = [\"ftp://x/\"]\n");
        assert!(bad.validate().is_err());
        // Missing trailing slash rejected (prefix-widening guard).
        let no_slash = cap_collection(
            "feed_url = \"https://e/f\"\nfeed_allowlist = [\"https://cdn.example/cap\"]\n",
        );
        assert!(no_slash.validate().is_err());
        // Allowlist without a feed is meaningless → rejected.
        let no_feed = cap_collection("data_path = \"x\"\nfeed_allowlist = [\"https://cdn/\"]\n");
        assert!(no_feed.validate().is_err());
    }

    /// Every `http://` CAP and STAC upstream is a warning naming its key,
    /// without credentials, and none of them stops the load (#1613).
    #[test]
    fn plain_http_upstreams_are_warned_about() {
        let cap = cap_collection(
            "feed_url = \"http://u:s3cret@feed.example/f?token=s3cret\"\n\
             feed_allowlist = [\"https://cdn.example/cap/\", \"http://cdn.example/cap/\"]\n",
        );
        assert!(cap.validate().is_ok());
        let warnings = cap.plain_http_warnings();
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(warnings[0].contains("cap 'feed_url' 'http://feed.example/f' is plain http"));
        assert!(warnings[1].contains("cap 'feed_allowlist' entry 'http://cdn.example/cap/'"));
        assert!(!warnings.concat().contains("s3cret"));

        let stac = |scheme: &str| {
            let config: ServerConfig = toml::from_str(&format!(
                "[server]\nhost = \"127.0.0.1\"\nport = 8000\n[[collections]]\nid = \"s\"\ntitle = \"S\"\ndescription = \"\"\n\
                 engine_type = \"geotiff\"\n[collections.geotiff]\nparameter = \"p\"\n\
                 unit = \"u\"\nstac_url = \"{scheme}://api.example/items\"\n\
                 stac_asset_allowlist = [\"{scheme}://cdn.example/\"]\n"
            ))
            .unwrap();
            config.plain_http_warnings()
        };
        assert!(stac("https").is_empty());
        let warnings = stac("HTTP");
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(warnings[0].contains("Collection 's': geotiff 'stac_url'"));
        assert!(warnings[1].contains("geotiff 'stac_asset_allowlist' entry"));
    }

    /// Every setting that names a remote server is warned about by its key,
    /// naming the release that will refuse it; `allow_insecure_http` accepts
    /// the whole collection's, a loopback host needs none, and a secure or
    /// local source says nothing (#1613).
    #[test]
    fn every_plain_http_source_is_warned_about_until_it_is_allowed() {
        let warnings = |engine: &str, table: &str, url: &str, allow: &str| {
            let body = table.replace("URL", url);
            let config: ServerConfig = toml::from_str(&format!(
                "[server]\nhost = \"127.0.0.1\"\nport = 8000\n[[collections]]\nid = \"c\"\n\
                 title = \"C\"\ndescription = \"\"\nengine_type = \"{engine}\"\n{allow}{body}"
            ))
            .unwrap_or_else(|e| panic!("{body}: {e}"));
            config.plain_http_warnings()
        };
        let wis2 = "broker = \"URL\"\ntopics = [\"cache/a/wis2/x/#\"]\n";
        let products = "provider = \"goes-r\"\nproducts = []\n";
        let cases = [
            ("odim", "'data_path'", "data_path = \"URL\"\n".into()),
            (
                "odim",
                "odim 'endpoint'",
                "[collections.odim]\nparameter = \"p\"\nunit = \"u\"\nendpoint = \"URL\"\n".into(),
            ),
            (
                "cap",
                "cap 'data_path'",
                "[collections.cap]\ndata_path = \"URL\"\n".into(),
            ),
            (
                "cap",
                "cap.wis2 'broker'",
                format!("[collections.cap.wis2]\n{wis2}"),
            ),
            (
                "bufr",
                "bufr 'data_path'",
                "[collections.bufr]\ndata_path = \"URL\"\n".into(),
            ),
            (
                "bufr",
                "bufr.wis2 'broker'",
                format!("[collections.bufr.wis2]\n{wis2}"),
            ),
            (
                "geotiff",
                "geotiff 'endpoint'",
                "[collections.geotiff]\nparameter = \"p\"\nunit = \"u\"\nendpoint = \"URL\"\n"
                    .into(),
            ),
            (
                "grib",
                "grib 'data_path'",
                "[collections.grib]\ndata_path = \"URL\"\n".into(),
            ),
            (
                "grib",
                "grib 'endpoint'",
                "[collections.grib]\nendpoint = \"URL\"\n".into(),
            ),
            (
                "grib",
                "grib.fallback 'endpoint'",
                "[collections.grib.fallback]\nendpoint = \"URL\"\nbucket = \"b\"\n".into(),
            ),
            (
                "netcdf",
                "netcdf 'data_path'",
                "[collections.netcdf]\ndata_path = \"URL\"\n".into(),
            ),
            (
                "netcdf",
                "netcdf 'catalog_url'",
                "[collections.netcdf]\ncatalog_url = \"URL\"\n".into(),
            ),
            (
                "satellite",
                "satellite 'data_path'",
                format!("[collections.satellite]\n{products}data_path = \"URL\"\n"),
            ),
            (
                "satellite",
                "satellite 'endpoint'",
                format!("[collections.satellite]\n{products}endpoint = \"URL\"\n"),
            ),
            (
                "zarr",
                "zarr 'data_path'",
                "[collections.zarr]\ndata_path = \"URL\"\n".into(),
            ),
            (
                "zarr",
                "zarr 'endpoint'",
                "[collections.zarr]\nendpoint = \"URL\"\n".into(),
            ),
        ];
        for (engine, key, table) in &cases {
            let table: &String = table;
            let plain = if key.contains("broker") {
                "mqtt"
            } else {
                "http"
            };
            let url = format!("{plain}://u:s3cret@10.0.0.7:8080/d/");
            let logged = warnings(engine, table, &url, "");
            assert_eq!(logged.len(), 1, "{key}: {logged:?}");
            let start =
                format!("Collection 'c': {key} '{plain}://10.0.0.7:8080/d/' is plain {plain}");
            assert!(logged[0].starts_with(&start), "{}", logged[0]);
            assert!(
                logged[0].contains("a future release will refuse"),
                "{}",
                logged[0]
            );
            assert!(!logged[0].contains("s3cret"), "{}", logged[0]);

            let none: [String; 0] = [];
            let allowed = warnings(engine, table, &url, "allow_insecure_http = true\n");
            assert_eq!(allowed, none, "{key}");
            for host in ["LOCALHOST:9000", "127.0.0.9", "[::1]:80", "u:p@localhost"] {
                let url = format!("{plain}://{host}/d/");
                assert_eq!(warnings(engine, table, &url, ""), none, "{key}: {host}");
            }
            for host in [
                "localhost.example",
                "localhost@far.example",
                "far.example\\\\@localhost",
            ] {
                let url = format!("{plain}://{host}/d/");
                assert_eq!(warnings(engine, table, &url, "").len(), 1, "{key}: {host}");
            }
            for url in [
                &format!("{plain}s://far.example/d/"),
                "/var/lib/d",
                "s3://bucket/d",
            ] {
                assert_eq!(warnings(engine, table, url, ""), none, "{key}: {url}");
            }
        }
    }

    #[test]
    fn cap_rejects_empty_language() {
        let cfg = cap_collection("data_path = \"x\"\nlanguage = \"  \"\n");
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn cap_rejects_bad_ttl_and_small_circle() {
        assert!(
            cap_collection("data_path = \"x\"\ndefault_ttl = \"banana\"\n")
                .validate()
                .is_err()
        );
        assert!(cap_collection("data_path = \"x\"\ncircle_segments = 2\n")
            .validate()
            .is_err());
    }

    fn wis2(body: &str) -> Wis2Config {
        toml::from_str(body).unwrap()
    }

    #[test]
    fn wis2_defaults_and_broker_parts() {
        let cfg = wis2("topics = [\"cache/a/wis2/se-smhi/#\"]\n");
        assert_eq!(cfg.broker, DEFAULT_WIS2_BROKER);
        assert_eq!(cfg.username, "everyone");
        assert_eq!(cfg.password, "everyone");
        assert_eq!(cfg.session_expiry_secs, 900);
        assert_eq!(cfg.keep_alive_secs, 30);
        assert_eq!(cfg.dedup_window, "PT1H");
        assert_eq!(cfg.degrade_after_secs, 120);
        assert_eq!(
            cfg.broker_parts(),
            Some((true, "globalbroker.meteo.fr".to_string(), 8883))
        );
        assert!(validate_wis2("c", "cap.wis2", &cfg).is_ok());

        let plain = wis2("broker = \"mqtt://broker.local\"\ntopics = [\"origin/a/wis2/x/#\"]\n");
        assert_eq!(
            plain.broker_parts(),
            Some((false, "broker.local".to_string(), 1883))
        );
        let with_port = wis2("broker = \"mqtts://gb.example:8884/\"\ntopics = [\"cache/a\"]\n");
        assert_eq!(
            with_port.broker_parts(),
            Some((true, "gb.example".to_string(), 8884))
        );
    }

    #[test]
    fn wis2_validation_rejects_bad_fields() {
        let bad = |body: &str| validate_wis2("c", "cap.wis2", &wis2(body)).is_err();
        // Missing / empty topics.
        assert!(bad(""));
        assert!(bad("topics = []\n"));
        assert!(bad("topics = [\" \"]\n"));
        // Wrong roots and shared subscriptions.
        assert!(bad("topics = [\"a/wis2/x/#\"]\n"));
        assert!(bad("topics = [\"$share/g/cache/a/wis2/x/#\"]\n"));
        assert!(bad("topics = [\"cache/a/wis2 /x\"]\n"));
        // Broker scheme / host.
        assert!(bad("broker = \"wss://host:443\"\ntopics = [\"cache/a\"]\n"));
        assert!(bad("broker = \"mqtts://\"\ntopics = [\"cache/a\"]\n"));
        assert!(bad(
            "broker = \"mqtts://host:notaport\"\ntopics = [\"cache/a\"]\n"
        ));
        assert!(bad(
            "broker = \"mqtts://host/path\"\ntopics = [\"cache/a\"]\n"
        ));
        // Credentials / ids.
        assert!(bad("username = \"\"\ntopics = [\"cache/a\"]\n"));
        assert!(bad("password_env = \"1BAD\"\ntopics = [\"cache/a\"]\n"));
        assert!(bad(
            "client_id_prefix = \"has space\"\ntopics = [\"cache/a\"]\n"
        ));
        // Numeric bounds.
        assert!(bad("session_expiry_secs = 86401\ntopics = [\"cache/a\"]\n"));
        assert!(bad("keep_alive_secs = 0\ntopics = [\"cache/a\"]\n"));
        assert!(bad("max_download_bytes = 0\ntopics = [\"cache/a\"]\n"));
        assert!(bad("degrade_after_secs = 0\ntopics = [\"cache/a\"]\n"));
        assert!(bad("dedup_window = \"1h\"\ntopics = [\"cache/a\"]\n"));
        // Allowlist entries must be https prefixes ending in '/' (the download
        // policy is https-only, so an http:// entry could never match).
        assert!(bad(
            "download_allowlist = [\"https://gc.example\"]\ntopics = [\"cache/a\"]\n"
        ));
        assert!(bad(
            "download_allowlist = [\"ftp://gc.example/\"]\ntopics = [\"cache/a\"]\n"
        ));
        assert!(bad(
            "download_allowlist = [\"http://gc.example/\"]\ntopics = [\"cache/a\"]\n"
        ));
        assert!(validate_wis2(
            "c",
            "cap.wis2",
            &wis2("download_allowlist = [\"https://gc.example/\"]\ntopics = [\"cache/a\"]\n")
        )
        .is_ok());
        // warmup: a positive ISO 8601 duration.
        assert!(bad("warmup = \"24h\"\ntopics = [\"cache/a\"]\n"));
        assert!(bad("warmup = \"PT0S\"\ntopics = [\"cache/a\"]\n"));
        assert!(bad("warmup = \"P1M\"\ntopics = [\"cache/a\"]\n"));
    }

    #[test]
    fn wis2_warmup_defaults_to_a_day() {
        let cfg = wis2("topics = [\"cache/a\"]\n");
        assert_eq!(cfg.warmup, None);
        assert_eq!(cfg.warmup_duration().unwrap(), chrono::Duration::hours(24));
        let cfg = wis2("topics = [\"cache/a\"]\nwarmup = \" PT6H \"\n");
        assert!(validate_wis2("c", "cap.wis2", &cfg).is_ok());
        assert_eq!(cfg.warmup_duration().unwrap(), chrono::Duration::hours(6));
        assert_eq!(Wis2Config::default().warmup, None);
    }

    #[test]
    fn cap_section_requires_cap_engine_type() {
        // [collections.cap] present but engine_type defaults to csv → rejected.
        let cfg = collection_with("[collections.cap]\ndata_path = \"x\"\n");
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn cap_engine_requires_cap_section() {
        let cfg = collection_with("engine_type = \"cap\"\napis = [\"features\"]\n");
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn cap_defaults_parse() {
        let cfg = cap_collection("data_path = \"testdata/cap\"\n");
        let cap = cfg.collections[0].cap.as_ref().unwrap();
        assert_eq!(cap.poll_interval_secs, 300);
        assert_eq!(cap.circle_segments, 64);
        assert_eq!(cap.status_filter, vec!["Actual".to_string()]);
        assert!(cap.language.is_none());
        assert_eq!(cap.geocode_property, "code");
        assert!(cap.geocode_geometry.is_none());
    }

    #[test]
    fn cap_geocode_fields_validate() {
        let ok = cap_collection(
            "data_path = \"x\"\ngeocode_geometry = \"emma.geojson\"\n\
             geocode_property = \"code\"\ngeocode_value_name = \"EMMA_ID\"\n",
        );
        assert!(ok.validate().is_ok());
        // Empty property / value_name rejected.
        assert!(cap_collection(
            "data_path = \"x\"\ngeocode_geometry = \"e.geojson\"\ngeocode_property = \"\"\n"
        )
        .validate()
        .is_err());
        assert!(
            cap_collection("data_path = \"x\"\ngeocode_value_name = \"\"\n")
                .validate()
                .is_err()
        );
    }

    #[test]
    fn grib_level_families_validate_and_reserve_derived_ids() {
        let cfg = grib_collection("data_path = \"testdata/grib-local\"\nlevel_types = [\"single\", \"pressure\", \"model\"]\n");
        cfg.validate().unwrap();
        for types in ["[]", "[\"pressure\", \"pressure\"]"] {
            let cfg = grib_collection(&format!("data_path = \"x\"\nlevel_types = {types}\n"));
            assert!(cfg.validate().is_err());
        }
        let mut collision = cfg;
        let mut manual = collision.collections[0].clone();
        manual.id = format!("{}-pressure", manual.id);
        manual.grib.as_mut().unwrap().level_types = None;
        collision.collections.push(manual);
        assert!(collision
            .validate()
            .unwrap_err()
            .to_string()
            .contains("derived collection ID"));
    }

    #[test]
    fn grib_local_data_path_validates() {
        // Local source: data_path alone, no prefix_pattern needed.
        let cfg = grib_collection("data_path = \"testdata/grib-local\"\n");
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn grib_message_cache_is_opt_in_and_changes_reload_identity() {
        let cfg = grib_collection("data_path = \"testdata/grib-local\"\n");
        let original = cfg.collections[0].grib.as_ref().unwrap();
        assert_eq!(original.message_cache_mb, None);
        assert_eq!(original.effective_message_cache_mb(), 0);
        let local = GribConfig::auto_local(
            "x".into(),
            ".idx".into(),
            ".grib2".into(),
            Some("wgrib2".into()),
        );
        assert_eq!(local.message_cache_mb, None);
        let enabled =
            grib_collection("data_path = \"testdata/grib-local\"\nmessage_cache_mb = 128\n");
        enabled.validate().unwrap();
        let updated = enabled.collections[0].grib.as_ref().unwrap();
        assert_eq!(updated.message_cache_mb, Some(CacheSize::Mib(128)));
        assert_eq!(updated.effective_message_cache_mb(), 128);
        assert_eq!(updated.grid_cache_mb, original.grid_cache_mb);
        assert_ne!(
            updated, original,
            "changed cache budgets must rebuild the engine"
        );
    }

    #[test]
    fn grib_point_index_cache_defaults_on_and_changes_reload_identity() {
        let cfg = grib_collection("data_path = \"testdata/grib-local\"\n");
        let original = cfg.collections[0].grib.as_ref().unwrap();
        assert_eq!(original.point_index_cache_mb, None);
        assert_eq!(original.effective_point_index_cache_mb(), 16);
        let local = GribConfig::auto_local(
            "x".into(),
            ".idx".into(),
            ".grib2".into(),
            Some("wgrib2".into()),
        );
        assert_eq!(local.point_index_cache_mb, None);
        assert_eq!(local.effective_point_index_cache_mb(), 16);
        let disabled =
            grib_collection("data_path = \"testdata/grib-local\"\npoint_index_cache_mb = 0\n");
        disabled.validate().unwrap();
        let updated = disabled.collections[0].grib.as_ref().unwrap();
        assert_eq!(updated.point_index_cache_mb, Some(CacheSize::Mib(0)));
        assert_eq!(updated.effective_point_index_cache_mb(), 0);
        assert_ne!(updated, original, "the kill switch must rebuild the engine");
    }

    /// #1333: an unset point-index cache takes 25 % of the message cache,
    /// never below 16 MiB; a size set, 0 included, wins. An unchanged
    /// config compares equal, so a reload keeps the engine.
    #[test]
    fn grib_point_index_cache_follows_the_message_cache_unless_set() {
        let grib = |body: &str| {
            let cfg = grib_collection(&format!("data_path = \"testdata/grib-local\"\n{body}"));
            cfg.validate().unwrap();
            cfg.collections[0].grib.clone().unwrap()
        };
        for (body, set, effective) in [
            ("", None, 16),
            ("message_cache_mb = 32\n", None, 16),
            ("message_cache_mb = 64\n", None, 16),
            ("message_cache_mb = 100\n", None, 25),
            ("message_cache_mb = 1024\n", None, 256),
            ("message_cache_mb = 4096\n", None, 1024),
            (
                "message_cache_mb = 1024\npoint_index_cache_mb = 16\n",
                Some(16),
                16,
            ),
            (
                "message_cache_mb = 1024\npoint_index_cache_mb = 0\n",
                Some(0),
                0,
            ),
            ("point_index_cache_mb = 64\n", Some(64), 64),
        ] {
            let config = grib(body);
            assert_eq!(
                config.point_index_cache_mb,
                set.map(CacheSize::Mib),
                "{body}"
            );
            assert_eq!(config.effective_point_index_cache_mb(), effective, "{body}");
            assert_eq!(
                config,
                grib(body),
                "{body}: an unchanged config reloads as it is"
            );
        }
        // A 0.25° GFS template 5.3 window: the indexes, about 115 KB each,
        // of every 0.81 MB message the message cache holds.
        let derived = grib("message_cache_mb = 1024\n").effective_point_index_cache_mb();
        assert!(derived * (1 << 20) / 115_000 >= 1024 * (1 << 20) / 810_000);
        assert_ne!(
            grib("message_cache_mb = 1024\n"),
            grib("message_cache_mb = 1024\npoint_index_cache_mb = 16\n"),
            "setting the size rebuilds the engine"
        );
    }

    /// #1335: the pre-warm is on unless a source turns it off, an
    /// auto-discovered source included, and turning it off rebuilds the
    /// engine.
    #[test]
    fn grib_prewarm_defaults_on_and_changes_reload_identity() {
        let cfg = grib_collection("data_path = \"testdata/grib-local\"\n");
        let original = cfg.collections[0].grib.as_ref().unwrap();
        assert!(original.prewarm);
        let local = GribConfig::auto_local(
            "x".into(),
            ".idx".into(),
            ".grib2".into(),
            Some("wgrib2".into()),
        );
        assert!(local.prewarm);
        let off = grib_collection("data_path = \"testdata/grib-local\"\nprewarm = false\n");
        off.validate().unwrap();
        let updated = off.collections[0].grib.as_ref().unwrap();
        assert!(!updated.prewarm);
        assert_ne!(updated, original, "turning it off must rebuild the engine");
    }

    /// #1335: the map read-ahead reads three steps ahead unless a source
    /// sets its depth, an auto-discovered source included; `0` turns it
    /// off, past the deepest is a load error, and a change rebuilds the
    /// engine.
    #[test]
    fn grib_read_ahead_defaults_to_three_steps_and_is_bounded() {
        let cfg = grib_collection("data_path = \"testdata/grib-local\"\n");
        let original = cfg.collections[0].grib.as_ref().unwrap();
        assert_eq!(original.read_ahead, 3);
        let local = GribConfig::auto_local(
            "x".into(),
            ".idx".into(),
            ".grib2".into(),
            Some("wgrib2".into()),
        );
        assert_eq!(local.read_ahead, DEFAULT_GRIB_READ_AHEAD);
        for depth in [0, MAX_GRIB_READ_AHEAD] {
            let body = format!("data_path = \"testdata/grib-local\"\nread_ahead = {depth}\n");
            let cfg = grib_collection(&body);
            cfg.validate().unwrap();
            let updated = cfg.collections[0].grib.as_ref().unwrap();
            assert_eq!(updated.read_ahead, depth);
            assert_ne!(updated, original, "a change rebuilds the engine");
        }
        let deep = grib_collection(&format!(
            "data_path = \"testdata/grib-local\"\nread_ahead = {}\n",
            MAX_GRIB_READ_AHEAD + 1
        ));
        let error = deep.validate().unwrap_err().to_string();
        assert!(error.contains("read_ahead must be at most 12"), "{error}");
    }

    /// #1569: the steps a run hour publishes, off unless set; a schedule
    /// that could never be met, or would do nothing, is a load error.
    #[test]
    fn grib_expected_steps_parse_and_are_validated() {
        let source = "endpoint = \"https://s3\"\nbucket = \"b\"\n\
                      prefix_pattern = \"%Y%m%d/{run}z/\"\nmax_runs = 1\n";
        let unset = grib_collection(source);
        let unset = unset.collections[0].grib.as_ref().unwrap();
        assert_eq!(unset.expected_step_hours(), Ok(BTreeMap::new()));

        let cfg = grib_collection(&format!(
            "{source}expected_steps = {{ \"00\" = \"0/144/3, 150/360/6\", \"06\" = \"0,3,6\" }}\n"
        ));
        cfg.validate().unwrap();
        let grib = cfg.collections[0].grib.as_ref().unwrap();
        assert_ne!(grib, unset, "a change rebuilds the engine");
        let hours = grib.expected_step_hours().unwrap();
        assert_eq!(hours.keys().copied().collect::<Vec<_>>(), [0, 6]);
        // ECMWF IFS open data at 00Z: every 3 h to 144 h, every 6 h to 360 h.
        assert_eq!(hours[&0].len(), 85);
        assert!(hours[&0].contains(&144) && !hours[&0].contains(&147));
        assert_eq!(hours[&0].last(), Some(&360));
        assert_eq!(hours[&6], BTreeSet::from([0, 3, 6]));

        let error = |line: &str| {
            let cfg = grib_collection(&format!("{source}{line}\n"));
            cfg.validate().unwrap_err().to_string()
        };
        for (schedule, why) in [
            ("{}", "names no run hour"),
            ("{ \"6\" = \"0\" }", "'6' is not a run hour"),
            ("{ \"24\" = \"0\" }", "'24' is not a run hour"),
            ("{ \"+6\" = \"0\" }", "'+6' is not a run hour"),
            ("{ \"03\" = \"0\" }", "'03' is not one of 'run_hours'"),
            ("{ \"00\" = \"\" }", "neither an hour"),
            ("{ \"00\" = \"0/144\" }", "neither an hour"),
            ("{ \"00\" = \"0/144/3,\" }", "neither an hour"),
            ("{ \"00\" = \"0-144\" }", "neither an hour"),
            ("{ \"00\" = \"0/144/0\" }", "does not end on its last step"),
            ("{ \"00\" = \"0/144/5\" }", "does not end on its last step"),
            ("{ \"00\" = \"144/0/3\" }", "does not end on its last step"),
            ("{ \"00\" = \"0/10000/1\" }", "more than 10000 steps"),
            ("{ \"00\" = \"4000000000\" }", "past the longest step"),
        ] {
            let error = error(&format!("expected_steps = {schedule}"));
            assert!(error.contains(why), "{schedule}: {error}");
            assert!(error.contains("grib expected_steps"), "{error}");
        }

        // Any run hour may be in a directory; without max_runs none leaves.
        let local = "data_path = \"d\"\nexpected_steps = { \"03\" = \"0/6/3\" }\n";
        let error = grib_collection(local).validate().unwrap_err().to_string();
        assert!(error.contains("needs 'max_runs'"), "{error}");
        grib_collection(&format!("{local}max_runs = 1\n"))
            .validate()
            .unwrap();
    }

    #[test]
    fn grib_remote_validates_with_prefix_pattern() {
        let cfg = grib_collection(
            "endpoint = \"https://s3\"\nbucket = \"b\"\nprefix_pattern = \"%Y%m%d/\"\n",
        );
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn grib_rejects_data_path_with_s3() {
        // Mutual exclusivity: local + S3 in one config is an error.
        let cfg = grib_collection("data_path = \"x\"\nendpoint = \"https://s3\"\nbucket = \"b\"\n");
        assert!(cfg.validate().is_err());
    }

    /// A `[grib.azure]` body naming the ECMWF mirror, with `line` added.
    fn azure_grib(line: &str) -> ServerConfig {
        grib_collection(&format!(
            "prefix_pattern = \"%Y%m%d/\"\n[collections.grib.azure]\n\
             account = \"ai4edataeuwest\"\ncontainer = \"ecmwf\"\n{line}\n"
        ))
    }

    #[test]
    fn grib_azure_source_validates_and_changes_reload_identity() {
        let cfg = azure_grib("token_url = \"https://tokens.example/ai4edataeuwest/ecmwf\"");
        cfg.validate().unwrap();
        let azure = cfg.collections[0].grib.as_ref().unwrap();
        assert_eq!(
            azure.azure.as_ref().unwrap().blob_endpoint(),
            "https://ai4edataeuwest.blob.core.windows.net"
        );
        let other = azure_grib("token_url = \"https://tokens.example/other\"");
        assert_ne!(Some(azure), other.collections[0].grib.as_ref());

        let emulator = azure_grib(
            "token_url = \"http://127.0.0.1:1/t\"\nendpoint = \"http://localhost:10000/dev/\"",
        );
        emulator.validate().unwrap();
        let emulator = emulator.collections[0].grib.as_ref().unwrap();
        assert_eq!(
            emulator.azure.as_ref().unwrap().blob_endpoint(),
            "http://localhost:10000/dev"
        );
    }

    /// The token must not travel in the clear, and a rejected URL, which
    /// may hold a secret, is not repeated in the error.
    #[test]
    fn grib_azure_source_rejects_unsafe_urls() {
        for url in [
            "http://tokens.example/t",
            "http://127.0.0.1.example/t",
            "http://localhost@tokens.example/t",
            "https://user:hunter2@tokens.example/t",
            "https://tokens.example/t?key=hunter2",
            "https://tokens.example/t#hunter2",
            "https:///t",
            "https://",
            "s3://tokens/t",
            "tokens.example/t",
            "",
        ] {
            for body in [
                format!("token_url = \"{url}\""),
                format!("token_url = \"https://ok.example/t\"\nendpoint = \"{url}\""),
            ] {
                let error = azure_grib(&body).validate().unwrap_err().to_string();
                assert!(error.contains("[grib.azure]"), "{url}: {error}");
                assert!(!error.contains("hunter2"), "{error}");
            }
        }
    }

    #[test]
    fn grib_azure_source_rejects_bad_names_and_a_second_source() {
        let body = |account: &str, container: &str, source: &str| {
            grib_collection(&format!(
                "{source}\nprefix_pattern = \"%Y/\"\n[collections.grib.azure]\n\
                 account = \"{account}\"\ncontainer = \"{container}\"\n\
                 token_url = \"https://t.example/t\"\n"
            ))
        };
        body("acc", "con-tainer", "").validate().unwrap();
        for (account, container) in [
            ("a", "ecmwf"),
            ("Upper", "ecmwf"),
            ("evil.example/x", "ecmwf"),
            ("acc", "ec"),
            ("acc", "-ecmwf"),
            ("acc", "ec--mwf"),
            ("acc", "ecmwf/x"),
        ] {
            assert!(body(account, container, "").validate().is_err());
        }
        for source in [
            "data_path = \"x\"",
            "endpoint = \"https://s3\"\nbucket = \"b\"",
            "bucket = \"b\"",
        ] {
            let error = body("acc", "ecmwf", source).validate().unwrap_err();
            assert!(error.to_string().contains("mutually exclusive"), "{error}");
        }
        let no_prefix = grib_collection(
            "[collections.grib.azure]\naccount = \"acc\"\ncontainer = \"ecmwf\"\n\
             token_url = \"https://t.example/t\"\n",
        );
        assert!(no_prefix.validate().is_err());
    }

    /// `[grib.fallback]` names one whole remote source, another than the
    /// first, which is remote too (#1560).
    #[test]
    fn grib_fallback_names_another_remote_source() {
        let s3 = "endpoint = \"https://s3\"\nbucket = \"b\"\n";
        let azure = "account = \"acc\"\ncontainer = \"ecmwf\"\n\
                     token_url = \"https://t.example/t\"\n";
        let config = |first: &str, second: &str| {
            grib_collection(&format!(
                "{first}prefix_pattern = \"%Y/\"\n[collections.grib.fallback]\n{second}"
            ))
        };
        let nested = format!("[collections.grib.fallback.azure]\n{azure}");
        config(s3, &nested).validate().unwrap();
        let other = s3.replace("\"b\"", "\"c\"");
        config(s3, &other).validate().unwrap();
        let first = format!("[collections.grib.azure]\n{azure}");
        grib_collection(&format!(
            "prefix_pattern = \"%Y/\"\n{first}[collections.grib.fallback]\n{s3}"
        ))
        .validate()
        .unwrap();

        for (first, second, why) in [
            (s3, s3, "it falls back from"),
            (s3, "", "requires either"),
            (s3, "bucket = \"c\"\n", "requires either"),
            (s3, &format!("{other}{nested}"), "requires either"),
            (s3, &nested.replace("https://t", "http://t"), "token_url"),
            ("data_path = \"x\"\n", &other, "remote source"),
        ] {
            let error = config(first, second).validate().unwrap_err().to_string();
            assert!(error.contains("[grib.fallback]"), "{error}");
            assert!(error.contains(why), "{error}");
        }
    }

    /// The shipped Azure-first example loads.
    #[test]
    fn the_ecmwf_azure_example_is_valid() {
        let example = include_str!("../../../collections.d/ecmwf-ifs-azure.toml.disabled");
        let collection: CollectionConfig = toml::from_str(example).unwrap();
        let grib = collection.grib.clone().unwrap();
        assert!(grib.azure.is_some() && grib.fallback.is_some());
        let mut config = grib_collection("data_path = \"x\"\n");
        config.collections = vec![collection];
        config.validate().unwrap();
    }

    /// The shipped WIS2 example loads.
    #[test]
    fn the_msc_gdps_wis2_example_is_valid() {
        let example = include_str!("../../../collections.d/msc-gdps-wis2.toml.disabled");
        let collection: CollectionConfig = toml::from_str(example).unwrap();
        let wis2 = collection.grib.as_ref().unwrap().wis2.as_ref().unwrap();
        assert_eq!(wis2.stale_after().unwrap(), chrono::Duration::hours(18));
        let mut config = grib_collection("data_path = \"x\"\n");
        config.collections = vec![collection];
        config.validate().unwrap();
    }

    #[test]
    fn grib_rejects_no_data_source() {
        let cfg = grib_collection("index_format = \"ecmwf-json\"\n");
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn grib_remote_rejects_missing_prefix_pattern() {
        let cfg = grib_collection("endpoint = \"https://s3\"\nbucket = \"b\"\n");
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn grib_rejects_partial_remote() {
        // endpoint without bucket (and vice versa) must be rejected at load,
        // not silently slip past validate() to fail later in the engine.
        let only_endpoint =
            grib_collection("endpoint = \"https://s3\"\nprefix_pattern = \"%Y/\"\n");
        assert!(only_endpoint.validate().is_err());
        let only_bucket = grib_collection("bucket = \"b\"\nprefix_pattern = \"%Y/\"\n");
        assert!(only_bucket.validate().is_err());
    }

    fn zarr_collection(zarr_body: &str) -> ServerConfig {
        collection_with(&format!(
            "engine_type = \"zarr\"\n[collections.zarr]\n{zarr_body}"
        ))
    }

    #[test]
    fn zarr_local_data_path_validates() {
        let cfg = zarr_collection("data_path = \"testdata/zarr-era5-t2m\"\nzarr_version = 3\n");
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn zarr_remote_validates_with_path() {
        let cfg =
            zarr_collection("endpoint = \"https://s3\"\nbucket = \"b\"\npath = \"data.zarr\"\n");
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn zarr_engine_requires_section() {
        // engine_type = "zarr" with no [collections.zarr] section is rejected.
        let cfg = collection_with("engine_type = \"zarr\"\n");
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn zarr_section_requires_matching_engine_type() {
        let cfg = collection_with("[collections.zarr]\ndata_path = \"x\"\n");
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn zarr_rejects_data_path_with_s3() {
        let cfg = zarr_collection("data_path = \"x\"\nendpoint = \"https://s3\"\nbucket = \"b\"\n");
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn zarr_rejects_no_data_source() {
        let cfg = zarr_collection("zarr_version = 3\n");
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn zarr_remote_rejects_missing_path() {
        let cfg = zarr_collection("endpoint = \"https://s3\"\nbucket = \"b\"\n");
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn zarr_rejects_invalid_version() {
        let cfg = zarr_collection("data_path = \"x\"\nzarr_version = 4\n");
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn zarr_icechunk_single_version_selector_ok() {
        let cfg = zarr_collection(
            "data_path = \"x\"\n[collections.zarr.icechunk]\nsnapshot = \"abc123\"\n",
        );
        assert!(cfg.validate().is_ok());
        // Default (no selector) is also fine — implies branch main HEAD.
        let cfg2 = zarr_collection("data_path = \"x\"\n[collections.zarr.icechunk]\n");
        assert!(cfg2.validate().is_ok());
    }

    #[test]
    fn zarr_icechunk_decoded_cache_default_and_disable_are_independent_of_payload_cache() {
        for (setting, expected) in [("", 256), ("decoded_cache_mb = 0\n", 0)] {
            let cfg = zarr_collection(&format!(
                "data_path = \"x\"\ncache_mb = 17\n[collections.zarr.icechunk]\n{setting}"
            ));
            assert!(cfg.validate().is_ok());
            let zarr = cfg.collections[0].zarr.as_ref().unwrap();
            assert_eq!(zarr.cache_mb, Some(CacheSize::Mib(17)));
            assert_eq!(zarr.effective_cache_mb(), 17);
            let icechunk = zarr.icechunk.as_ref().unwrap();
            assert_eq!(icechunk.effective_decoded_cache_mb(), expected);
        }
    }

    #[test]
    fn zarr_icechunk_rejects_multiple_version_selectors() {
        let cfg = zarr_collection(
            "data_path = \"x\"\n[collections.zarr.icechunk]\nbranch = \"main\"\ntag = \"v1\"\n",
        );
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn zarr_icechunk_rejects_empty_selector() {
        let cfg =
            zarr_collection("data_path = \"x\"\n[collections.zarr.icechunk]\nbranch = \"\"\n");
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn zarr_rejects_absolute_or_traversal_path() {
        // An absolute `path` would make PathBuf::join discard `data_path`.
        let abs = zarr_collection("data_path = \"x\"\npath = \"/etc/passwd\"\n");
        assert!(abs.validate().is_err());
        let dotdot = zarr_collection("data_path = \"x\"\npath = \"../escape.zarr\"\n");
        assert!(dotdot.validate().is_err());
        // A normal relative sub-path is fine.
        let ok = zarr_collection("data_path = \"x\"\npath = \"sub/data.zarr\"\n");
        assert!(ok.validate().is_ok());
    }

    /// #1049: a root or a drive is refused on every platform, as Windows
    /// parses it, though on Unix `\x` and `C:x` are plain names and on
    /// Windows `/x` and `\x` are not absolute. Literal TOML strings, so
    /// the backslashes reach `path` as written.
    #[test]
    fn zarr_rejects_a_root_or_drive_path_on_every_platform() {
        let path = |p: &str| zarr_collection(&format!("data_path = \"x\"\npath = '{p}'\n"));
        for rejected in [
            "/x",
            r"\x",
            "C:x",
            r"C:\x",
            "c:/x",
            "//server/share/x",
            r"\\server\share\x",
            r"\\?\C:\x",
            r"sub\..\..\x",
        ] {
            let Err(err) = path(rejected).validate() else {
                panic!("{rejected:?} must be rejected");
            };
            assert!(
                err.to_string()
                    .contains("zarr 'path' must be a relative path"),
                "{rejected:?}: {err}"
            );
            assert!(zarr_path_escapes_its_root(rejected), "{rejected:?}");
        }
        // A colon anywhere but after a single leading letter is no drive.
        for accepted in [
            "x",
            "sub/data.zarr",
            r"sub\data.zarr",
            "ab:c/data.zarr",
            "2026-01-01T00:00:00Z.zarr",
            "store/C:x",
        ] {
            assert!(path(accepted).validate().is_ok(), "{accepted:?}");
        }
        // Whatever this platform's `Path` finds is refused too.
        for case in ["/x", r"\x", "C:x", r"\\server\share\x", "x", "ab:c"] {
            let parsed = std::path::Path::new(case);
            if parsed.has_root()
                || parsed
                    .components()
                    .any(|c| matches!(c, std::path::Component::Prefix(_)))
            {
                assert!(zarr_path_escapes_its_root(case), "{case:?}");
            }
        }
    }

    #[test]
    fn validate_nowcast_config_pairing() {
        // engine_type nowcast requires the section…
        let missing = collection_with("engine_type = \"nowcast\"\n");
        assert!(missing.validate().is_err());
        // …and the section requires the engine type.
        let mismatched = collection_with(
            "engine_type = \"csv\"\ndata_path = \"x.csv\"\n[collections.nowcast]\nsource = \"radar\"\n",
        );
        assert!(mismatched.validate().is_err());
        // Self-referential and empty sources are rejected.
        let self_ref =
            collection_with("engine_type = \"nowcast\"\n[collections.nowcast]\nsource = \"c\"\n");
        assert!(self_ref.validate().is_err());
        let empty =
            collection_with("engine_type = \"nowcast\"\n[collections.nowcast]\nsource = \" \"\n");
        assert!(empty.validate().is_err());
        // A well-formed pair passes.
        let ok = collection_with(
            "engine_type = \"nowcast\"\n[collections.nowcast]\nsource = \"radar\"\n",
        );
        assert!(ok.validate().is_ok());
    }

    /// #1379: `engine_type = "period"` and `[collections.period]` come
    /// together, the source names another collection, the Marshall–Palmer
    /// defaults fill an empty `rain_rate`, and an unknown key is an error.
    #[test]
    fn validate_period_config_pairing() {
        let section = |source: &str| {
            format!(
                "[collections.period]\nsource = \"{source}\"\nwindows = [\"PT1H\"]\n\
                 rain_rate = {{}}\n"
            )
        };
        assert!(collection_with("engine_type = \"period\"\n")
            .validate()
            .is_err());
        assert!(collection_with(&format!(
            "engine_type = \"csv\"\ndata_path = \"x.csv\"\n{}",
            section("radar")
        ))
        .validate()
        .is_err());
        for source in ["c", " "] {
            let bad = collection_with(&format!("engine_type = \"period\"\n{}", section(source)));
            assert!(bad.validate().is_err(), "source {source:?}");
        }
        let ok = collection_with(&format!("engine_type = \"period\"\n{}", section("radar")));
        assert!(ok.validate().is_ok());
        let period = ok.collections[0].period.as_ref().unwrap();
        assert_eq!(period.statistic, "sum");
        assert_eq!(period.min_coverage, 0.9);
        // A 36 M-cell composite (4963 × 7316) stays native by default.
        assert_eq!(period.max_pixels, 40_000_000);
        // Frames read in strips of at most 4 Mi cells: 64 MiB boxed.
        assert_eq!(period.read_strip_cells, 4 * 1024 * 1024);
        let zr = period.rain_rate.as_ref().unwrap();
        assert_eq!((zr.a, zr.b, zr.min_dbz), (200.0, 1.6, 7.0));

        let typo = format!(
            "[server]\nhost=\"127.0.0.1\"\nport=8000\n\n[[collections]]\nid=\"c\"\n\
             title=\"t\"\ndescription=\"d\"\nengine_type = \"period\"\n{}windos = [\"PT3H\"]\n",
            section("radar")
        );
        assert!(toml::from_str::<ServerConfig>(&typo).is_err());
    }

    #[test]
    fn validate_station_grid_config_pairing() {
        let section = |source: &str| {
            format!(
                "[collections.station_grid]\nsource = \"{source}\"\nparameters = [\"t2m\"]\n\
                 grid = {{ bbox = [19.0, 59.0, 32.0, 71.0], resolution = 0.1 }}\n"
            )
        };
        assert!(collection_with("engine_type = \"station-grid\"\n")
            .validate()
            .is_err());
        let mismatched = collection_with(&format!(
            "engine_type = \"csv\"\ndata_path = \"x.csv\"\n{}",
            section("obs")
        ));
        assert!(mismatched.validate().is_err());
        for source in ["c", " "] {
            let bad = collection_with(&format!(
                "engine_type = \"station-grid\"\n{}",
                section(source)
            ));
            assert!(bad.validate().is_err(), "{source:?}");
        }
        let ok = collection_with(&format!(
            "engine_type = \"station-grid\"\n{}",
            section("obs")
        ));
        assert!(ok.validate().is_ok());
        let grid = ok.collections[0].station_grid.as_ref().unwrap();
        assert_eq!(
            (
                grid.method.as_str(),
                grid.max_neighbours,
                grid.grid.crs.as_str()
            ),
            ("idw", 8, "EPSG:4326")
        );
        // A misspelt key is an error, not a silent default.
        let typo = format!(
            "engine_type = \"station-grid\"\n{}max_neighbors = 4\n",
            section("obs")
        );
        let parsed: Result<ServerConfig, _> = toml::from_str(&format!(
            "[server]\nhost=\"127.0.0.1\"\nport=8000\n\n[[collections]]\nid=\"c\"\n\
             title=\"t\"\ndescription=\"d\"\n{typo}"
        ));
        assert!(parsed.is_err());
    }

    /// #1206: the terrain and mask collections are named by id, never this
    /// collection or an empty string; the table forms parse.
    #[test]
    fn validate_station_grid_auxiliary_sources() {
        let grid = |extra: &str| {
            collection_with(&format!(
                "engine_type = \"station-grid\"\n[collections.station_grid]\n\
                 source = \"obs\"\nparameters = [\"t2m\", {{ name = \"td\", lapse_rate = -2.0 }}]\n\
                 grid = {{ bbox = [19.0, 59.0, 32.0, 71.0], resolution = 0.1 }}\n{extra}"
            ))
        };
        let ok = grid(
            "elevation_source = \"dem\"\nland_mask_source = \"land\"\n\
             exclude_where = { exclude_from_gridding = true }\n",
        );
        assert!(ok.validate().is_ok());
        let parsed = ok.collections[0].station_grid.as_ref().unwrap();
        assert_eq!(parsed.elevation_source.as_deref(), Some("dem"));
        assert_eq!(parsed.land_mask_source.as_deref(), Some("land"));
        assert_eq!(parsed.parameters[1].lapse_rate(), Some(-2.0));
        assert_eq!(parsed.exclude_where.0.len(), 1);
        for (extra, needle) in [
            (
                "elevation_source = \"c\"\n",
                "elevation_source cannot be the collection",
            ),
            (
                "land_mask_source = \"c\"\n",
                "land_mask_source cannot be the collection",
            ),
            (
                "elevation_source = \" \"\n",
                "elevation_source must be a collection id",
            ),
            (
                "land_mask_source = \"\"\n",
                "land_mask_source must be a collection id",
            ),
        ] {
            let err = grid(extra).validate().unwrap_err().to_string();
            assert!(err.contains(needle), "{extra}: {err}");
        }
    }

    #[test]
    fn validate_rejects_empty_keyword() {
        let cfg = collection_with("keywords = [\"ok\", \"  \"]\n");
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn validate_rejects_empty_license_title() {
        let cfg = collection_with("[collections.license]\ntitle = \"\"\n");
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn validate_rejects_non_http_license_url() {
        let cfg = collection_with("[collections.license]\ntitle = \"X\"\nurl = \"ftp://x/y\"\n");
        assert!(cfg.validate().is_err());
    }

    /// A license `type` must look like a media type and needs the `url` it
    /// describes.
    #[test]
    fn validate_checks_license_type() {
        let license = |fields: &str| {
            collection_with(&format!("[collections.license]\ntitle = \"X\"\n{fields}"))
                .validate()
                .map_err(|e| e.to_string())
        };
        let url = "url = \"https://example.com/lic\"\n";
        assert!(license(&format!("{url}type = \"text/plain; charset=utf-8\"\n")).is_ok());
        assert!(license(&format!("{url}type = \"application/pdf\"\n")).is_ok());
        for bad in ["pdf", "text/", "/html", "text/ html", ""] {
            let err = license(&format!("{url}type = \"{bad}\"\n")).unwrap_err();
            assert!(err.contains("'type' must be a media type"), "{bad}: {err}");
        }
        let err = license("type = \"text/html\"\n").unwrap_err();
        assert!(err.contains("'type' needs a 'url'"), "{err}");
    }

    /// #41: `level` takes a TOML integer or float; unset is the first level.
    #[test]
    fn querydata_level_parses_and_must_be_finite() {
        let level =
            |line: &str| -> Option<f64> { toml::from_str::<QueryDataConfig>(line).unwrap().level };
        assert_eq!(level("level = 850"), Some(850.0));
        assert_eq!(level("level = 0.5"), Some(0.5));
        assert_eq!(level(""), None);
        for (value, ok) in [("850", true), ("nan", false), ("inf", false)] {
            let config = collection_with(&format!("[collections.querydata]\nlevel = {value}\n"));
            assert_eq!(config.validate().is_ok(), ok, "{value}");
        }
    }

    /// #325: `[attribution]` is trimmed and checked like the licence, and is
    /// served as Common Part 2's `attribution` with its media type.
    #[test]
    fn attribution_parses_validates_and_encodes() {
        let attribution = |fields: &str| {
            let config = collection_with(&format!("[collections.attribution]\n{fields}"));
            config
                .validate()
                .map(|()| config.collections[0].attribution.clone().unwrap())
                .map_err(|e| e.to_string())
        };
        let linked = attribution(
            "title = \"  Example <Met> Institute \"\nurl = \" https://met.example/?a=1&b=2 \"\n",
        )
        .unwrap();
        assert_eq!(linked.title, "Example <Met> Institute");
        assert_eq!(
            linked.markup(),
            (
                "<a href=\"https://met.example/?a=1&amp;b=2\">Example &lt;Met&gt; Institute</a>"
                    .to_string(),
                "text/html"
            )
        );
        let plain = attribution("title = \"Example Institute\"\n").unwrap();
        assert_eq!(
            plain.markup(),
            ("Example Institute".to_string(), "text/plain")
        );
        for (bad, what) in [
            ("title = \"  \"\n", "'title' must not be empty"),
            (
                "title = \"X\"\nurl = \"ftp://x/y\"\n",
                "'url' must be an http(s) URL",
            ),
        ] {
            let err = attribution(bad).unwrap_err();
            assert!(
                err.contains("[collections.attribution]") && err.contains(what),
                "{err}"
            );
        }
        assert!(toml::from_str::<AttributionConfig>("url = \"https://x\"").is_err());
    }

    /// `derive_wind` (#897): on by default for the engines that report u/v
    /// components, off with `false`; rejected where it would do nothing,
    /// and a non-boolean is a parse error.
    #[test]
    fn derive_wind_defaults_on_and_opts_out_per_collection() {
        let grib = grib_collection("data_path = \"/data\"\n");
        assert_eq!(grib.collections[0].derive_wind, None);
        assert!(grib.collections[0].derives_wind());
        let off = collection_with(
            "engine_type = \"grib\"\nderive_wind = false\n\
             [collections.grib]\ndata_path = \"/data\"\n",
        );
        assert!(!off.collections[0].derives_wind());
        assert!(off.validate().is_ok());
        // NetCDF states its components by CF standard_name (#1067).
        let netcdf = collection_with(
            "engine_type = \"netcdf\"\n[collections.netcdf]\ndata_path = \"/data\"\n",
        );
        assert!(netcdf.collections[0].derives_wind());
        assert!(netcdf.validate().is_ok());
        let csv = collection_with("derive_wind = true\n");
        assert!(!csv.collections[0].derives_wind(), "csv has no components");
        let err = csv.validate().unwrap_err().to_string();
        assert!(
            err.contains(
                "'derive_wind' applies only to engine types grib, querydata, zarr, netcdf"
            ),
            "{err}"
        );
        let toml = "[server]\nhost=\"h\"\nport=1\n[[collections]]\nid=\"c\"\ntitle=\"t\"\n\
                    description=\"d\"\nengine_type=\"grib\"\nderive_wind=\"no\"\n";
        assert!(toml::from_str::<ServerConfig>(toml).is_err());
    }

    /// `expected_interval` (#1375): an ISO 8601 duration on the engines
    /// that report a data age, rejected on any other and when it does not
    /// parse as a positive duration.
    #[test]
    fn expected_interval_overrides_on_data_age_engines_only() {
        let netcdf = |extra: &str| {
            collection_with(&format!(
                "engine_type = \"netcdf\"\n{extra}[collections.netcdf]\ndata_path = \"/data\"\n"
            ))
        };
        let none = netcdf("");
        assert!(none.validate().is_ok());
        assert_eq!(none.collections[0].expected_interval_override(), None);
        let six_hours = netcdf("expected_interval = \"PT6H\"\n");
        assert!(six_hours.validate().is_ok());
        assert_eq!(
            six_hours.collections[0].expected_interval_override(),
            Some(chrono::Duration::hours(6))
        );
        for bad in ["6h", "PT0S", "-PT1H", "P1M"] {
            let err = netcdf(&format!("expected_interval = \"{bad}\"\n"))
                .validate()
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("'expected_interval' is not a valid positive ISO 8601 duration"),
                "{bad}: {err}"
            );
        }
        let csv = collection_with("expected_interval = \"PT1H\"\n");
        let err = csv.validate().unwrap_err().to_string();
        assert!(
            err.contains(
                "'expected_interval' applies only to engine types geotiff, querydata, bufr, \
                 satellite, netcdf, nowcast, which report a data age, not 'csv'"
            ),
            "{err}"
        );
    }

    /// `derive_geopotential_height` (#948): on by default for the engines
    /// whose sources identify geopotential, off with `false` (wind stays
    /// on); rejected where it would do nothing, QueryData included.
    #[test]
    fn derive_geopotential_height_defaults_on_and_opts_out_per_collection() {
        let grib = grib_collection("data_path = \"/data\"\n");
        assert_eq!(grib.collections[0].derive_geopotential_height, None);
        assert!(grib.collections[0].derives_geopotential_height());
        let off = collection_with(
            "engine_type = \"grib\"\nderive_geopotential_height = false\n\
             [collections.grib]\ndata_path = \"/data\"\n",
        );
        assert!(!off.collections[0].derives_geopotential_height());
        assert!(
            off.collections[0].derives_wind(),
            "each derivation opts out alone"
        );
        assert!(off.validate().is_ok());
        for engine in ["netcdf", "zarr"] {
            let on = collection_with(&format!("engine_type = \"{engine}\"\n"));
            assert!(on.collections[0].derives_geopotential_height(), "{engine}");
        }
        // Unset, the key changes nothing on any other engine: those
        // collections validate and load as before, QueryData included.
        for extra in [
            "engine_type = \"querydata\"\ndata_path = \"/data\"\n",
            "engine_type = \"geotiff\"\n[collections.geotiff]\n\
             filename_template = \"r_%Y%m%dT%H%MZ.tif\"\nparameter = \"r\"\nunit = \"dBZ\"\n",
            "",
        ] {
            let cfg = collection_with(extra);
            assert_eq!(cfg.collections[0].derive_geopotential_height, None);
            assert!(!cfg.collections[0].derives_geopotential_height());
            cfg.validate()
                .unwrap_or_else(|e| panic!("{extra:?} must load without the key: {e}"));
        }
        for (engine, section) in [("querydata", "data_path = \"/data\"\n"), ("csv", "")] {
            let cfg = collection_with(&format!(
                "engine_type = \"{engine}\"\n{section}derive_geopotential_height = true\n"
            ));
            assert!(
                !cfg.collections[0].derives_geopotential_height(),
                "{engine}"
            );
            let err = cfg.validate().unwrap_err().to_string();
            assert!(
                err.contains(
                    "'derive_geopotential_height' applies only to engine types grib, zarr, \
                     netcdf, not '"
                ),
                "{engine}: {err}"
            );
        }
        let toml = "[server]\nhost=\"h\"\nport=1\n[[collections]]\nid=\"c\"\ntitle=\"t\"\n\
                    description=\"d\"\nengine_type=\"grib\"\n\
                    derive_geopotential_height=\"no\"\n";
        assert!(toml::from_str::<ServerConfig>(toml).is_err());
    }

    /// `derive_humidity` (#898): on by default for the engines whose
    /// sources identify temperature and humidity, QueryData included, off
    /// with `false` (the other derivations stay on); rejected where it
    /// would do nothing.
    #[test]
    fn derive_humidity_defaults_on_and_opts_out_per_collection() {
        let grib = grib_collection("data_path = \"/data\"\n");
        assert_eq!(grib.collections[0].derive_humidity, None);
        assert!(grib.collections[0].derives_humidity());
        let off = collection_with(
            "engine_type = \"grib\"\nderive_humidity = false\n\
             [collections.grib]\ndata_path = \"/data\"\n",
        );
        assert!(!off.collections[0].derives_humidity());
        assert!(off.collections[0].derives_wind());
        assert!(off.collections[0].derives_geopotential_height());
        assert!(off.validate().is_ok());
        for engine in ["netcdf", "zarr"] {
            let on = collection_with(&format!("engine_type = \"{engine}\"\n"));
            assert!(on.collections[0].derives_humidity(), "{engine}");
        }
        let qd = collection_with("engine_type = \"querydata\"\ndata_path = \"/data\"\n");
        assert!(qd.collections[0].derives_humidity());
        assert!(qd.validate().is_ok());
        let geotiff = collection_with(
            "engine_type = \"geotiff\"\n[collections.geotiff]\n\
             filename_template = \"r_%Y%m%dT%H%MZ.tif\"\nparameter = \"r\"\nunit = \"dBZ\"\n",
        );
        assert!(!geotiff.collections[0].derives_humidity());
        assert!(geotiff.validate().is_ok(), "unset, the key changes nothing");
        let csv = collection_with("derive_humidity = true\n");
        assert!(!csv.collections[0].derives_humidity());
        let err = csv.validate().unwrap_err().to_string();
        assert!(
            err.contains(
                "'derive_humidity' applies only to engine types grib, querydata, zarr, \
                 netcdf, not 'csv'"
            ),
            "{err}"
        );
        let toml = "[server]\nhost=\"h\"\nport=1\n[[collections]]\nid=\"c\"\ntitle=\"t\"\n\
                    description=\"d\"\nengine_type=\"grib\"\nderive_humidity=\"no\"\n";
        assert!(toml::from_str::<ServerConfig>(toml).is_err());
    }

    #[test]
    fn validate_accepts_valid_keywords_and_license() {
        let cfg = collection_with(
            "keywords = [\"radar\"]\n[collections.license]\ntitle = \"CC-BY-4.0\"\n",
        );
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn from_file_without_collections_dir() {
        let tmp = TempDir::new().unwrap();
        let config_toml = r#"
[server]
host = "127.0.0.1"
port = 8000

[[collections]]
id = "test"
title = "Test"
description = "A test"
"#;
        let path = write_config(tmp.path(), "config.toml", config_toml);
        let (config, warnings) = ServerConfig::from_file(path.to_str().unwrap()).unwrap();
        assert_eq!(config.collections.len(), 1);
        assert_eq!(config.collections[0].id, "test");
        assert!(warnings.is_empty());
    }

    #[test]
    fn watch_collections_dir_defaults_off_with_500ms_debounce() {
        let tmp = TempDir::new().unwrap();
        let path = write_config(
            tmp.path(),
            "config.toml",
            r#"
[server]
host = "127.0.0.1"
port = 8000

[[collections]]
id = "test"
title = "Test"
description = "A test"
"#,
        );
        let (config, _) = ServerConfig::from_file(path.to_str().unwrap()).unwrap();
        assert!(!config.server.watch_collections_dir);
        assert_eq!(config.server.watch_debounce_ms, 500);
    }

    #[test]
    fn watch_collections_dir_parses_explicit_values() {
        let tmp = TempDir::new().unwrap();
        let path = write_config(
            tmp.path(),
            "config.toml",
            r#"
[server]
host = "127.0.0.1"
port = 8000
watch_collections_dir = true
watch_debounce_ms = 250

[[collections]]
id = "test"
title = "Test"
description = "A test"
"#,
        );
        let (config, _) = ServerConfig::from_file(path.to_str().unwrap()).unwrap();
        assert!(config.server.watch_collections_dir);
        assert_eq!(config.server.watch_debounce_ms, 250);
    }

    fn load_render_concurrency(line: &str) -> Result<Option<usize>, String> {
        let tmp = TempDir::new().unwrap();
        let toml = format!("[server]\nhost = \"127.0.0.1\"\nport = 8000\n{line}\n");
        let path = write_config(tmp.path(), "config.toml", &toml);
        ServerConfig::from_file(path.to_str().unwrap())
            .map(|(config, _)| config.server.render_concurrency)
            .map_err(|e| e.to_string())
    }

    #[test]
    fn render_concurrency_is_optional_and_parses_explicit_values() {
        assert_eq!(load_render_concurrency(""), Ok(None));
        assert_eq!(
            ServerConfig::default_for_auto().server.render_concurrency,
            None
        );
        assert_eq!(
            load_render_concurrency("render_concurrency = 1"),
            Ok(Some(1))
        );
        assert_eq!(
            load_render_concurrency("render_concurrency = 512"),
            Ok(Some(MAX_RENDER_CONCURRENCY))
        );
    }

    /// #586: a separate address for `/metrics`, off unless set; a value
    /// that is no address fails the load.
    #[test]
    fn ops_listen_is_optional_and_must_be_an_address() {
        let load = |line: &str| {
            let tmp = TempDir::new().unwrap();
            let toml = format!("[server]\nhost = \"127.0.0.1\"\nport = 8000\n{line}\n");
            let path = write_config(tmp.path(), "config.toml", &toml);
            ServerConfig::from_file(path.to_str().unwrap())
                .map(|(config, _)| config.server.ops_listen)
                .map_err(|e| e.to_string())
        };
        assert_eq!(load(""), Ok(None));
        for address in ["127.0.0.1:9000", "0.0.0.0:9000", "[::1]:9000"] {
            let line = format!("ops_listen = \" {address} \"");
            assert_eq!(load(&line), Ok(Some(address.to_string())));
        }
        for wrong in ["", "9000", "127.0.0.1", "localhost:9000", ":9000"] {
            let error = load(&format!("ops_listen = \"{wrong}\"")).unwrap_err();
            assert!(error.contains("[server] ops_listen must be"), "{error}");
        }
    }

    #[test]
    fn state_dir_is_optional_and_resolves_against_the_config_dir() {
        let load = |line: &str| {
            let tmp = TempDir::new().unwrap();
            let toml = format!("[server]\nhost = \"127.0.0.1\"\nport = 8000\n{line}\n");
            let path = write_config(tmp.path(), "config.toml", &toml);
            ServerConfig::from_file(path.to_str().unwrap())
                .map(|(config, _)| config.server.state_dir_path(&path))
                .map_err(|e| e.to_string())
        };
        assert_eq!(load(""), Ok(None));
        assert_eq!(ServerConfig::default_for_auto().server.state_dir, None);
        let resolved = load("state_dir = \"state\"").unwrap().unwrap();
        assert!(
            resolved.is_absolute() && resolved.ends_with("state"),
            "{resolved:?}"
        );
        let abs = std::env::temp_dir().join("mc-state");
        let line = format!("state_dir = {:?}", abs.to_str().unwrap());
        assert_eq!(load(&line), Ok(Some(abs)));
        let err = load("state_dir = \"  \"").unwrap_err();
        assert!(err.contains("state_dir must not be empty"), "{err}");
        // A bare relative config path resolves against the working directory.
        let settings = ServerConfig::default_for_auto().server;
        let settings = ServerSettings {
            state_dir: Some("state".into()),
            ..settings
        };
        assert_eq!(
            settings.state_dir_path(std::path::Path::new("config.toml")),
            Some(std::path::PathBuf::from("state"))
        );
    }

    /// `[server] startup_concurrency` and `startup_readiness_grace_secs`
    /// (#317): defaults, explicit values, and the concurrency's range.
    #[test]
    fn startup_load_settings_default_parse_and_bound() {
        let tmp = TempDir::new().unwrap();
        let load = |line: &str| {
            let toml = format!("[server]\nhost = \"127.0.0.1\"\nport = 8000\n{line}\n");
            let path = write_config(tmp.path(), "config.toml", &toml);
            ServerConfig::from_file(path.to_str().unwrap())
                .map(|(config, _)| {
                    (
                        config.server.startup_concurrency,
                        config.server.startup_readiness_grace_secs,
                    )
                })
                .map_err(|e| e.to_string())
        };
        assert_eq!(load(""), Ok((4, 300)));
        let auto = ServerConfig::default_for_auto().server;
        assert_eq!(
            (auto.startup_concurrency, auto.startup_readiness_grace_secs),
            (4, 300)
        );
        assert_eq!(
            load("startup_concurrency = 1\nstartup_readiness_grace_secs = 0"),
            Ok((1, 0))
        );
        assert_eq!(load("startup_concurrency = 64"), Ok((64, 300)));
        for value in [0, MAX_STARTUP_CONCURRENCY + 1] {
            let err = load(&format!("startup_concurrency = {value}")).unwrap_err();
            assert!(
                err.contains("startup_concurrency must be between 1 and 64")
                    && err.contains(&format!("got {value}")),
                "{err}"
            );
        }
    }

    #[test]
    fn render_concurrency_out_of_range_is_a_load_error() {
        for value in [0, MAX_RENDER_CONCURRENCY + 1] {
            let err = load_render_concurrency(&format!("render_concurrency = {value}"))
                .expect_err("out-of-range render_concurrency must fail the load");
            assert!(
                err.contains("render_concurrency must be between 1 and 512")
                    && err.contains(&format!("got {value}")),
                "{err}"
            );
        }
        assert!(load_render_concurrency("render_concurrency = -1").is_err());
    }

    #[test]
    fn from_file_with_collections_dir() {
        let tmp = TempDir::new().unwrap();
        let collections_dir = tmp.path().join("collections.d");
        fs::create_dir(&collections_dir).unwrap();

        let config_toml = r#"
[server]
host = "127.0.0.1"
port = 8000
collections_dir = "collections.d"

[[collections]]
id = "inline"
title = "Inline"
description = "Inline collection"
"#;
        write_config(tmp.path(), "config.toml", config_toml);
        write_config(
            &collections_dir,
            "alpha.toml",
            &minimal_collection_toml("alpha"),
        );
        write_config(
            &collections_dir,
            "beta.toml",
            &minimal_collection_toml("beta"),
        );

        let path = tmp.path().join("config.toml");
        let (config, _warnings) = ServerConfig::from_file(path.to_str().unwrap()).unwrap();

        assert_eq!(config.collections.len(), 3);
        assert_eq!(config.collections[0].id, "inline");
        // Directory collections sorted alphabetically
        assert_eq!(config.collections[1].id, "alpha");
        assert_eq!(config.collections[2].id, "beta");
    }

    #[test]
    fn collections_dir_only_no_inline() {
        let tmp = TempDir::new().unwrap();
        let collections_dir = tmp.path().join("collections.d");
        fs::create_dir(&collections_dir).unwrap();

        let config_toml = r#"
[server]
host = "127.0.0.1"
port = 8000
collections_dir = "collections.d"
"#;
        write_config(tmp.path(), "config.toml", config_toml);
        write_config(
            &collections_dir,
            "radar.toml",
            &minimal_collection_toml("radar"),
        );

        let path = tmp.path().join("config.toml");
        let (config, _) = ServerConfig::from_file(path.to_str().unwrap()).unwrap();
        assert_eq!(config.collections.len(), 1);
        assert_eq!(config.collections[0].id, "radar");
    }

    /// #1534: an id no API can serve is a load error, any other unusual one
    /// loads with a warning naming it, inline or in a collections file, and
    /// an id of unreserved characters says nothing.
    #[test]
    fn unusual_collection_ids_warn_and_unusable_ones_are_rejected() {
        let load = |id: &str, in_dir: bool| {
            let tmp = TempDir::new().unwrap();
            fs::create_dir(tmp.path().join("collections.d")).unwrap();
            // Debug escapes are TOML's for these ids, but for `\u{..}`.
            let quoted = match id {
                "a\u{1}b" => r#""a\u0001b""#.to_string(),
                id => format!("{id:?}"),
            };
            let collection = format!(
                "id = {quoted}\ntitle = \"T\"\ndescription = \"D\"\ndata_path = \"x.csv\"\n"
            );
            let mut config = "[server]\nhost = \"127.0.0.1\"\nport = 8000\n\
                              collections_dir = \"collections.d\"\n"
                .to_string();
            if in_dir {
                write_config(&tmp.path().join("collections.d"), "c.toml", &collection);
            } else {
                config.push_str(&format!("[[collections]]\n{collection}"));
            }
            write_config(tmp.path(), "config.toml", &config);
            ServerConfig::from_file(tmp.path().join("config.toml").to_str().unwrap()).map(
                |(_, warnings)| {
                    warnings
                        .into_iter()
                        .filter(|w| w.contains("percent-encode"))
                        .collect::<Vec<_>>()
                },
            )
        };
        for in_dir in [false, true] {
            for id in ["", "a/b", "a\u{1}b", "a\nb", ".", ".."] {
                let error = load(id, in_dir).unwrap_err().to_string();
                assert!(error.contains("'id'"), "{id:?}: {error}");
            }
            for id in [
                "a b", "50%", "a+b", "sää", "a?b", "a#b", "a&b", "a:b", "{z}", " a",
            ] {
                let warnings = load(id, in_dir).unwrap();
                assert_eq!(warnings.len(), 1, "{id:?}: {warnings:?}");
                assert!(
                    warnings[0].starts_with(&format!("Collection {id:?}:")),
                    "{warnings:?}"
                );
            }
            assert!(load("Radar-eu_1.0~x", in_dir).unwrap().is_empty());
        }
    }

    #[test]
    fn duplicate_id_across_inline_and_dir() {
        let tmp = TempDir::new().unwrap();
        let collections_dir = tmp.path().join("collections.d");
        fs::create_dir(&collections_dir).unwrap();

        let config_toml = r#"
[server]
host = "127.0.0.1"
port = 8000
collections_dir = "collections.d"

[[collections]]
id = "radar"
title = "Inline Radar"
description = "Inline"
"#;
        write_config(tmp.path(), "config.toml", config_toml);
        write_config(
            &collections_dir,
            "radar.toml",
            &minimal_collection_toml("radar"),
        );

        let path = tmp.path().join("config.toml");
        let result = ServerConfig::from_file(path.to_str().unwrap());
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("Duplicate collection ID 'radar'"),
            "got: {err}"
        );
    }

    #[test]
    fn grib_files_refuse_the_settings_of_an_indexed_source() {
        let load = |extra: &str| {
            let text = format!(
                r#"
                [server]
                host = "127.0.0.1"
                port = 8000
                [[collections]]
                id = "files"
                title = "Files"
                description = "Files"
                engine_type = "grib"
                [collections.grib]
                data_path = "https://example.com/"
                max_runs = 1
                {extra}
                [collections.grib.files]
                filename_template = "{{parameter}}_%Y%m%d{{run}}_{{lead}}.grib2"
                leads = "0"
                parameters = [{{ file = "T" }}]
                "#
            );
            toml::from_str::<ServerConfig>(&text).unwrap().validate()
        };
        load("").unwrap();
        for (key, setting) in [
            ("endpoint", r#"endpoint = "https://example.com""#),
            ("bucket", r#"bucket = "b""#),
            ("fallback", r#"fallback = { bucket = "b" }"#),
            ("index_suffix", r#"index_suffix = ".idx""#),
        ] {
            let error = load(setting).unwrap_err().to_string();
            assert!(error.contains(&format!("'{key}'")), "{error}");
        }
    }

    /// `[grib.wis2]` announces the files of `[grib.files]`; an unknown key,
    /// one of the other engines' included, is an error naming it.
    #[test]
    fn grib_wis2_needs_a_files_table_and_links_to_it() {
        const TOPIC: &str = "topics = [\"cache/a/wis2/ca-eccc-msc/data/core/weather/#\"]\n";
        const FILES: &str = "[collections.grib.files]\nleads = \"0\"\n\
            filename_template = \"{parameter}_%Y%m%d{run}_{lead}.grib2\"\n\
            parameters = [{ file = \"T\" }]\n";
        let load = |data_path: &str, files: &str, wis2: &str| -> Result<ServerConfig, String> {
            let text = format!(
                "[server]\nhost = \"127.0.0.1\"\nport = 8000\n[[collections]]\nid = \"g\"\n\
                 title = \"G\"\ndescription = \"\"\nengine_type = \"grib\"\n[collections.grib]\n\
                 data_path = \"{data_path}\"\nmax_runs = 1\n{files}[collections.grib.wis2]\n{wis2}"
            );
            let config: ServerConfig = toml::from_str(&text).map_err(|e| e.to_string())?;
            config.validate().map_err(|e| e.to_string())?;
            Ok(config)
        };
        let config = load("https://example.com/", FILES, TOPIC).unwrap();
        let wis2 = config.collections[0].grib.as_ref().unwrap().wis2.as_ref();
        let wis2 = wis2.unwrap();
        assert_eq!(wis2.stale_after().unwrap(), chrono::Duration::hours(24));
        assert_eq!(wis2.subscription().topics, wis2.topics);
        assert_eq!(wis2.subscription().broker, Wis2Config::default().broker);

        let refused = |data_path: &str, files: &str, extra: &str, reason: &str| {
            let why = load(data_path, files, &format!("{TOPIC}{extra}")).unwrap_err();
            assert!(why.contains(reason), "{extra}: {why}");
        };
        let http = "https://example.com/";
        refused(http, "", "", "there is none");
        refused("/data", FILES, "", "'download_allowlist'");
        refused(http, FILES, "stale_after = \"soon\"\n", "stale_after");
        refused(http, FILES, "warmup = \"PT1H\"\n", "`warmup`");
        refused(http, FILES, "topic = \"x\"\n", "`topic`");
        refused(
            http,
            FILES,
            "download_allowlist = [\"http://a.example/\"]\n",
            "[grib.wis2].download_allowlist",
        );
    }

    #[test]
    fn duplicate_id_across_dir_files() {
        let tmp = TempDir::new().unwrap();
        let collections_dir = tmp.path().join("collections.d");
        fs::create_dir(&collections_dir).unwrap();

        let config_toml = r#"
[server]
host = "127.0.0.1"
port = 8000
collections_dir = "collections.d"
"#;
        write_config(tmp.path(), "config.toml", config_toml);
        write_config(
            &collections_dir,
            "a.toml",
            &minimal_collection_toml("same-id"),
        );
        write_config(
            &collections_dir,
            "b.toml",
            &minimal_collection_toml("same-id"),
        );

        let path = tmp.path().join("config.toml");
        let result = ServerConfig::from_file(path.to_str().unwrap());
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("Duplicate collection ID 'same-id'"));
    }

    #[test]
    fn non_toml_files_ignored() {
        let tmp = TempDir::new().unwrap();
        let collections_dir = tmp.path().join("collections.d");
        fs::create_dir(&collections_dir).unwrap();

        let config_toml = r#"
[server]
host = "127.0.0.1"
port = 8000
collections_dir = "collections.d"
"#;
        write_config(tmp.path(), "config.toml", config_toml);
        write_config(
            &collections_dir,
            "radar.toml",
            &minimal_collection_toml("radar"),
        );
        write_config(&collections_dir, "radar.toml.disabled", "invalid toml {{{}");
        write_config(&collections_dir, "README.md", "# Collections");
        write_config(&collections_dir, "backup.bak", "junk");

        let path = tmp.path().join("config.toml");
        let (config, _) = ServerConfig::from_file(path.to_str().unwrap()).unwrap();
        assert_eq!(config.collections.len(), 1);
        assert_eq!(config.collections[0].id, "radar");
    }

    #[test]
    fn malformed_toml_in_dir() {
        let tmp = TempDir::new().unwrap();
        let collections_dir = tmp.path().join("collections.d");
        fs::create_dir(&collections_dir).unwrap();

        let config_toml = r#"
[server]
host = "127.0.0.1"
port = 8000
collections_dir = "collections.d"
"#;
        write_config(tmp.path(), "config.toml", config_toml);
        write_config(&collections_dir, "bad.toml", "this is not valid {{ toml");

        let path = tmp.path().join("config.toml");
        let result = ServerConfig::from_file(path.to_str().unwrap());
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("bad.toml"),
            "error should name the file, got: {err}"
        );
    }

    #[test]
    fn missing_collections_dir_is_error() {
        let tmp = TempDir::new().unwrap();
        let config_toml = r#"
[server]
host = "127.0.0.1"
port = 8000
collections_dir = "nonexistent"
"#;
        write_config(tmp.path(), "config.toml", config_toml);

        let path = tmp.path().join("config.toml");
        let result = ServerConfig::from_file(path.to_str().unwrap());
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("nonexistent"));
    }

    #[test]
    fn empty_dir_warns() {
        let tmp = TempDir::new().unwrap();
        let collections_dir = tmp.path().join("collections.d");
        fs::create_dir(&collections_dir).unwrap();

        let config_toml = r#"
[server]
host = "127.0.0.1"
port = 8000
collections_dir = "collections.d"
"#;
        write_config(tmp.path(), "config.toml", config_toml);

        let path = tmp.path().join("config.toml");
        let (config, warnings) = ServerConfig::from_file(path.to_str().unwrap()).unwrap();
        assert!(config.collections.is_empty());
        assert!(warnings.iter().any(|w| w.contains("no .toml files")));
    }

    #[test]
    fn filename_stem_mismatch_warns() {
        let tmp = TempDir::new().unwrap();
        let collections_dir = tmp.path().join("collections.d");
        fs::create_dir(&collections_dir).unwrap();

        let config_toml = r#"
[server]
host = "127.0.0.1"
port = 8000
collections_dir = "collections.d"
"#;
        write_config(tmp.path(), "config.toml", config_toml);
        // File named "radar.toml" but id is "weather"
        write_config(
            &collections_dir,
            "radar.toml",
            &minimal_collection_toml("weather"),
        );

        let path = tmp.path().join("config.toml");
        let (config, warnings) = ServerConfig::from_file(path.to_str().unwrap()).unwrap();
        assert_eq!(config.collections.len(), 1);
        assert_eq!(config.collections[0].id, "weather");
        assert!(warnings
            .iter()
            .any(|w| w.contains("differs from collection id")));
    }

    #[test]
    fn alphabetical_ordering() {
        let tmp = TempDir::new().unwrap();
        let collections_dir = tmp.path().join("collections.d");
        fs::create_dir(&collections_dir).unwrap();

        let config_toml = r#"
[server]
host = "127.0.0.1"
port = 8000
collections_dir = "collections.d"
"#;
        write_config(tmp.path(), "config.toml", config_toml);
        write_config(
            &collections_dir,
            "02-beta.toml",
            &minimal_collection_toml("beta"),
        );
        write_config(
            &collections_dir,
            "01-alpha.toml",
            &minimal_collection_toml("alpha"),
        );
        write_config(
            &collections_dir,
            "03-gamma.toml",
            &minimal_collection_toml("gamma"),
        );

        let path = tmp.path().join("config.toml");
        let (config, _) = ServerConfig::from_file(path.to_str().unwrap()).unwrap();
        let ids: Vec<&str> = config.collections.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, vec!["alpha", "beta", "gamma"]);
    }

    // ---- style_bundles ------------------------------------------------------

    fn radar_bundle_toml() -> &'static str {
        r#"
[[style_bundles]]
id = "radar_multi"

[style_bundles.default]
colormap = "radar_bookbinder"

[[style_bundles.extras]]
name = "radar_dbz"
title = "MeteoCore Radar"
colormap = "radar_dbz"

[[style_bundles.extras]]
name = "radar_fmi"
title = "FMI Radar"
colormap = "radar_fmi"
"#
    }

    #[test]
    fn style_bundle_parses_and_collection_reference_resolves() {
        let tmp = TempDir::new().unwrap();
        let config_toml = format!(
            r#"
[server]
host = "127.0.0.1"
port = 8000

{bundle}

[[collections]]
id = "radar-dwd"
title = "DWD"
description = "DWD"
engine_type = "geotiff"

[collections.geotiff]
filename_template = "radar_%Y%m%dT%H%MZ.tif"
parameter = "reflectivity"
unit = "dBZ"
data_path = "/tmp"

[collections.wms]
style_bundle = "radar_multi"
"#,
            bundle = radar_bundle_toml()
        );
        let path = write_config(tmp.path(), "config.toml", &config_toml);
        let (config, _) = ServerConfig::from_file(path.to_str().unwrap()).unwrap();
        assert_eq!(config.style_bundles.len(), 1);
        assert_eq!(config.style_bundles[0].id, "radar_multi");
        assert_eq!(config.style_bundles[0].extras.len(), 2);
        assert_eq!(
            config.collections[0]
                .wms
                .as_ref()
                .unwrap()
                .style_bundle
                .as_deref(),
            Some("radar_multi")
        );
    }

    #[test]
    fn duplicate_style_bundle_id_rejected() {
        let tmp = TempDir::new().unwrap();
        let config_toml = r#"
[server]
host = "127.0.0.1"
port = 8000

[[style_bundles]]
id = "dup"
[style_bundles.default]
colormap = "viridis"

[[style_bundles]]
id = "dup"
[style_bundles.default]
colormap = "grayscale"
"#;
        let path = write_config(tmp.path(), "config.toml", config_toml);
        let err = ServerConfig::from_file(path.to_str().unwrap())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("Duplicate style_bundle ID 'dup'"),
            "got: {err}"
        );
    }

    #[test]
    fn unknown_style_bundle_reference_rejected() {
        let tmp = TempDir::new().unwrap();
        let config_toml = r#"
[server]
host = "127.0.0.1"
port = 8000

[[collections]]
id = "radar-dwd"
title = "DWD"
description = "DWD"
engine_type = "geotiff"

[collections.geotiff]
filename_template = "radar_%Y%m%dT%H%MZ.tif"
parameter = "reflectivity"
unit = "dBZ"
data_path = "/tmp"

[collections.wms]
style_bundle = "missing"
"#;
        let path = write_config(tmp.path(), "config.toml", config_toml);
        let err = ServerConfig::from_file(path.to_str().unwrap())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("style_bundle 'missing' is not defined"),
            "got: {err}"
        );
    }

    #[test]
    fn style_bundle_merges_with_inline_fields() {
        // Bundles v2: inline [wms] fields and [[wms.styles]]/[[wms.parameters]]
        // are allowed next to style_bundle — they merge slot-wise at style
        // resolution (inline wins). The old mutual-exclusion error is gone.
        let tmp = TempDir::new().unwrap();
        let config_toml = format!(
            r#"
[server]
host = "127.0.0.1"
port = 8000

{bundle}

[[collections]]
id = "radar-dwd"
title = "DWD"
description = "DWD"
engine_type = "geotiff"

[collections.geotiff]
filename_template = "radar_%Y%m%dT%H%MZ.tif"
parameter = "reflectivity"
unit = "dBZ"
data_path = "/tmp"

[collections.wms]
style_bundle = "radar_multi"
min = -10.0
max = 80.0

[[collections.wms.styles]]
name = "extra"
colormap = "viridis"

[[collections.wms.parameters]]
name = "DBZH"
colormap = "viridis"
"#,
            bundle = radar_bundle_toml()
        );
        let path = write_config(tmp.path(), "config.toml", &config_toml);
        ServerConfig::from_file(path.to_str().unwrap())
            .expect("bundle + inline fields is valid since bundles v2");
    }

    #[test]
    fn inline_style_needs_name_or_colormap() {
        let tmp = TempDir::new().unwrap();
        let config_toml = r##"
[server]
host = "127.0.0.1"
port = 8000

[[collections]]
id = "c"
title = "t"
description = "d"
engine_type = "geotiff"

[collections.geotiff]
filename_template = "x_%Y.tif"
parameter = "p"
unit = "u"
data_path = "/tmp"

[[collections.wms.styles]]
color_stops = [ { value = 0.0, color = "#000000" } ]
"##;
        let path = write_config(tmp.path(), "config.toml", config_toml);
        let err = ServerConfig::from_file(path.to_str().unwrap())
            .unwrap_err()
            .to_string();
        assert!(err.contains("needs a 'name'"), "got: {err}");
    }

    #[test]
    fn inline_style_duplicate_and_default_names_rejected() {
        let tmp = TempDir::new().unwrap();
        let base = r#"
[server]
host = "127.0.0.1"
port = 8000

[[collections]]
id = "c"
title = "t"
description = "d"
engine_type = "geotiff"

[collections.geotiff]
filename_template = "x_%Y.tif"
parameter = "p"
unit = "u"
data_path = "/tmp"
"#;
        // Two unnamed entries deriving the same name from one colormap.
        let dup = format!(
            "{base}\n[[collections.wms.styles]]\ncolormap = \"viridis\"\nmax = 10.0\n\n[[collections.wms.styles]]\ncolormap = \"viridis\"\nmax = 50.0\n"
        );
        let path = write_config(tmp.path(), "config.toml", &dup);
        let err = ServerConfig::from_file(path.to_str().unwrap())
            .unwrap_err()
            .to_string();
        assert!(err.contains("duplicate [[wms.styles]] name"), "got: {err}");

        // Effective name "default" is reserved.
        let reserved = format!(
            "{base}\n[[collections.wms.styles]]\nname = \"default\"\ncolormap = \"viridis\"\n"
        );
        let path = write_config(tmp.path(), "config2.toml", &reserved);
        let err = ServerConfig::from_file(path.to_str().unwrap())
            .unwrap_err()
            .to_string();
        assert!(err.contains("cannot be named"), "got: {err}");
    }

    /// Contour styles (#1378): `[[wms.styles]]`, bundle extras and
    /// `[[parameter_defaults.contours]]` load when well formed; every bad
    /// value, a range without a fill, a lines-only style without a name,
    /// and an unknown key inside the contour table fail the load.
    #[test]
    fn contour_styles_are_validated_at_load() {
        let base = r#"
[server]
host = "127.0.0.1"
port = 8000

[[collections]]
id = "c"
title = "t"
description = "d"
engine_type = "geotiff"

[collections.geotiff]
filename_template = "x_%Y.tif"
parameter = "p"
unit = "hPa"
data_path = "/tmp"
"#;
        let load = |extra: &str| {
            toml::from_str::<ServerConfig>(&format!("{base}\n{extra}"))
                .map_err(|e| e.to_string())
                .and_then(|c| c.validate().map(|()| c).map_err(|e| e.to_string()))
        };

        let ok = load(
            "[[collections.wms.styles]]\nname = \"isobars\"\n\
             contour = { interval = 4, base = 0, color = \"#000000cc\", width = 1.5 }\n\n\
             [[collections.wms.styles]]\nname = \"isobars_filled\"\ncolormap = \"pressure\"\n\
             min = 950\nmax = 1050\ncontour = { interval = 2 }\n",
        )
        .expect("well-formed contour styles load");
        let styles = &ok.collections[0].wms.as_ref().unwrap().styles;
        assert_eq!(
            styles[0].contour,
            Some(ContourConfig {
                interval: 4.0,
                base: 0.0,
                color: Some("#000000cc".into()),
                width: Some(1.5),
            })
        );
        assert_eq!(styles[1].contour.as_ref().unwrap().base, 0.0);

        for (bad, expected) in [
            ("contour = { interval = 0 }", "interval must be a positive"),
            ("contour = { interval = -4 }", "interval must be a positive"),
            (
                "contour = { interval = nan }",
                "interval must be a positive",
            ),
            (
                "contour = { interval = 4, base = inf }",
                "base must be a finite",
            ),
            (
                "contour = { interval = 4, color = \"black\" }",
                "contour color",
            ),
            ("contour = { interval = 4, width = 0 }", "width must be"),
            ("contour = { interval = 4, width = 9 }", "width must be"),
            (
                "contour = { interval = 4, step = 2 }",
                "unknown field `step`",
            ),
            (
                "contour = { interval = 4 }\nmin = 1",
                "min/max set the range",
            ),
        ] {
            let err = load(&format!(
                "[[collections.wms.styles]]\nname = \"isobars\"\n{bad}\n"
            ))
            .expect_err(bad);
            assert!(err.contains(expected), "{bad}: {err}");
        }
        let err = load("[[collections.wms.styles]]\ncontour = { interval = 4 }\n")
            .expect_err("a lines-only style has no colormap to name it");
        assert!(err.contains("needs a 'name'"), "{err}");

        // Bundle extras take the same table, with the same checks.
        let bundle = |extra: &str| {
            format!(
                "[[style_bundles]]\nid = \"b\"\n[style_bundles.default]\ncolormap = \"pressure\"\n\
                 [[style_bundles.extras]]\nname = \"isobars\"\n{extra}\n"
            )
        };
        let ok = load(&bundle("contour = { interval = 4 }")).expect("bundle contour loads");
        assert_eq!(
            ok.style_bundles[0].extras[0]
                .contour
                .as_ref()
                .unwrap()
                .interval,
            4.0
        );
        let err = load(&bundle("contour = { interval = 4, width = 20 }")).expect_err("width");
        assert!(err.contains("Style bundle 'b' style 'isobars'"), "{err}");

        // `[[parameter_defaults.contours]]`.
        let rule = |contours: &str| {
            format!(
                "[[parameter_defaults]]\nnames = [\"msl\"]\ncolormap = \"pressure\"\n{contours}\n"
            )
        };
        let ok = load(&rule(
            "contour_title = \"Isobars\"\n[[parameter_defaults.contours]]\nunit = \"hPa\"\n\
             interval = 2\n",
        ))
        .expect("parameter default contours load");
        assert_eq!(
            ok.parameter_defaults[0].contours.as_deref().map(<[_]>::len),
            Some(1)
        );
        assert_eq!(
            load(&rule("contours = []")).unwrap().parameter_defaults[0].contours,
            Some(Vec::new())
        );
        for (bad, expected) in [
            (
                "[[parameter_defaults.contours]]\nunit = \"hPa\"\ninterval = 0\n",
                "interval must be a positive",
            ),
            (
                "[[parameter_defaults.contours]]\nunit = \"\"\ninterval = 4\n",
                "'unit' must not be empty",
            ),
            (
                "[[parameter_defaults.contours]]\nunit = \"hPa\"\ninterval = 4\nlabel = \"x\"\n",
                "unknown field `label`",
            ),
        ] {
            let err = load(&rule(bad)).expect_err(bad);
            assert!(err.contains(expected), "{bad}: {err}");
        }
    }

    /// A key a `[[wms.styles]]` entry or bundle extra does not know loads,
    /// with one warning naming the collection or bundle, the style and the
    /// key: one invalid collection file rejects the whole config, so a stray
    /// key in a deployed config must not stop the server at its restart.
    #[test]
    fn stray_style_keys_warn_and_load() {
        let config: ServerConfig = toml::from_str(
            r#"
[server]
host = "127.0.0.1"
port = 8000

[[style_bundles]]
id = "b"
[style_bundles.default]
colormap = "pressure"
contour = { interval = 4 }
[[style_bundles.extras]]
name = "isobars"
contours = { interval = 4 }
[[style_bundles.parameters]]
name = "msl"
contour = { interval = 4 }

[[collections]]
id = "c"
title = "t"
description = "d"
engine_type = "geotiff"

[collections.geotiff]
filename_template = "x_%Y.tif"
parameter = "p"
unit = "hPa"
data_path = "/tmp"

[collections.wms]
contour = { interval = 4 }
webp_quality = 80

[[collections.wms.parameters]]
name = "msl"
colormap = "pressure"
contour = { interval = 4 }

[[collections.wms.styles]]
name = "isobars"
interval = 4
legacy_opacity = 0.5
contour = { interval = 4 }

[[collections.wms.styles]]
colormap = "viridis"
min = 950
"#,
        )
        .expect("stray style keys load");
        config.validate().expect("and validate");
        let styles = &config.collections[0].wms.as_ref().unwrap().styles;
        assert_eq!(styles[0].contour.as_ref().unwrap().interval, 4.0);
        assert_eq!(styles[1].min, Some(950.0), "known keys still parse");
        assert!(styles[1].unknown_keys.is_empty());
        assert_eq!(
            config.collections[0].wms.as_ref().unwrap().webp_quality,
            Some(80)
        );
        // A contour table where it draws nothing says where it belongs.
        let misplaced = " (a contour table draws lines only in a [[wms.styles]] entry or a \
                         [[style_bundles.extras]] entry)";
        assert_eq!(
            config.style_key_warnings(),
            vec![
                format!("Style bundle 'b' default: unknown key(s) 'contour' ignored{misplaced}"),
                "Style bundle 'b' extra 'isobars': no colormap, color_stops or contour, so it \
                 draws the generic viridis palette; set one of them"
                    .to_string(),
                "Style bundle 'b' extra 'isobars': unknown key(s) 'contours' ignored".to_string(),
                format!(
                    "Style bundle 'b' parameters entry 'msl': unknown key(s) 'contour' \
                     ignored{misplaced}"
                ),
                format!("Collection 'c' [wms]: unknown key(s) 'contour' ignored{misplaced}"),
                "Collection 'c' [[wms.styles]] 'isobars': unknown key(s) 'interval', \
                 'legacy_opacity' ignored"
                    .to_string(),
                format!(
                    "Collection 'c' [[wms.parameters]] 'msl': unknown key(s) 'contour' \
                     ignored{misplaced}"
                ),
            ]
        );
    }

    /// #97: a named style with nothing to draw with loads, with a WARN, in a
    /// bundle and in `[[wms.styles]]`; any one of the three silences it.
    #[test]
    fn a_named_style_without_a_palette_is_warned_about() {
        let config: ServerConfig = toml::from_str(
            r##"
[server]
host = "127.0.0.1"
port = 8000

[[style_bundles]]
id = "b"
default = {}
[[style_bundles.extras]]
name = "bare"
min = 0.0
[[style_bundles.extras]]
name = "stops"
color_stops = [{ value = 0.0, color = "#000000" }]
[[style_bundles.extras]]
name = "lines"
contour = { interval = 4.0 }
[[style_bundles.extras]]
colormap = "grayscale"

[[collections]]
id = "c"
title = "t"
description = "d"
data_path = "x.csv"
[[collections.wms.styles]]
name = "empty"
"##,
        )
        .unwrap();
        config.validate().expect("a bare style still loads");
        let text = "no colormap, color_stops or contour, so it draws the generic viridis \
                    palette; set one of them";
        assert_eq!(
            config.style_key_warnings(),
            [
                format!("Style bundle 'b' extra 'bare': {text}"),
                format!("Collection 'c' [[wms.styles]] 'empty': {text}"),
            ]
        );
    }

    #[test]
    fn bundle_extra_needs_name_or_colormap() {
        let tmp = TempDir::new().unwrap();
        let config_toml = r##"
[server]
host = "127.0.0.1"
port = 8000

[[style_bundles]]
id = "b"
[style_bundles.default]
colormap = "viridis"
[[style_bundles.extras]]
color_stops = [ { value = 0.0, color = "#000000" } ]
"##;
        let path = write_config(tmp.path(), "config.toml", config_toml);
        let err = ServerConfig::from_file(path.to_str().unwrap())
            .unwrap_err()
            .to_string();
        assert!(err.contains("needs a 'name'"), "got: {err}");
    }

    #[test]
    fn bundle_parameters_validated() {
        let tmp = TempDir::new().unwrap();
        // Duplicate parameter names within a bundle are rejected.
        let config_toml = r#"
[server]
host = "127.0.0.1"
port = 8000

[[style_bundles]]
id = "vol"
[style_bundles.default]
colormap = "radar_dbz"
[[style_bundles.parameters]]
name = "VRADH"
colormap = "radial_velocity"
[[style_bundles.parameters]]
name = "VRADH"
colormap = "viridis"
"#;
        let path = write_config(tmp.path(), "config.toml", config_toml);
        let err = ServerConfig::from_file(path.to_str().unwrap())
            .unwrap_err()
            .to_string();
        assert!(err.contains("duplicate parameters entry"), "got: {err}");

        // Empty parameter name rejected.
        let config_toml = r#"
[server]
host = "127.0.0.1"
port = 8000

[[style_bundles]]
id = "vol"
[style_bundles.default]
colormap = "radar_dbz"
[[style_bundles.parameters]]
name = ""
colormap = "viridis"
"#;
        let path = write_config(tmp.path(), "config2.toml", config_toml);
        let err = ServerConfig::from_file(path.to_str().unwrap())
            .unwrap_err()
            .to_string();
        assert!(err.contains("empty 'name' field"), "got: {err}");
    }

    #[test]
    fn empty_style_bundle_id_rejected() {
        let tmp = TempDir::new().unwrap();
        let config_toml = r#"
[server]
host = "127.0.0.1"
port = 8000

[[style_bundles]]
id = ""
[style_bundles.default]
colormap = "viridis"
"#;
        let path = write_config(tmp.path(), "config.toml", config_toml);
        let err = ServerConfig::from_file(path.to_str().unwrap())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("Style bundle has an empty 'id' field"),
            "got: {err}"
        );
    }

    #[test]
    fn extra_with_empty_name_rejected() {
        let tmp = TempDir::new().unwrap();
        let config_toml = r#"
[server]
host = "127.0.0.1"
port = 8000

[[style_bundles]]
id = "radar_multi"
[style_bundles.default]
colormap = "radar_dbz"

[[style_bundles.extras]]
name = ""
colormap = "radar_fmi"
"#;
        let path = write_config(tmp.path(), "config.toml", config_toml);
        let err = ServerConfig::from_file(path.to_str().unwrap())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("Style bundle 'radar_multi': extra has an empty 'name' field"),
            "got: {err}"
        );
    }

    /// A `parameters` list may not be combined with `parameter`, repeat a
    /// name or hold an empty entry, in `[[wms.styles]]` and bundle extras.
    #[test]
    fn style_parameters_list_rules() {
        let tmp = TempDir::new().unwrap();
        let load = |style: &str, extra: &str| {
            let toml = format!(
                r#"
[server]
host = "127.0.0.1"
port = 8000

[[style_bundles]]
id = "temperature"
[style_bundles.default]
colormap = "temperature"

[[style_bundles.extras]]
name = "wide"
colormap = "viridis"
{extra}

[[collections]]
id = "c"
title = "t"
description = "d"
engine_type = "geotiff"

[collections.geotiff]
filename_template = "x_%Y.tif"
parameter = "p"
unit = "u"
data_path = "/tmp"

[[collections.wms.styles]]
name = "fmi"
colormap = "viridis"
{style}
"#
            );
            let path = write_config(tmp.path(), "config.toml", &toml);
            ServerConfig::from_file(path.to_str().unwrap()).map_err(|e| e.to_string())
        };

        let ok = r#"parameters = ["t", "2t", "TMP"]"#;
        let config = load(ok, ok).expect("a parameters list loads").0;
        let wms = config.collections[0].wms.as_ref().unwrap();
        assert_eq!(wms.styles[0].parameters, ["t", "2t", "TMP"]);
        assert_eq!(
            config.style_bundles[0].extras[0].parameters,
            ["t", "2t", "TMP"]
        );

        let both = "parameter = \"t\"\nparameters = [\"2t\"]";
        let err = load(both, "").unwrap_err();
        assert!(
            err.contains("Collection 'c': style 'fmi' sets both 'parameter' and 'parameters'"),
            "got: {err}"
        );
        let err = load("", both).unwrap_err();
        assert!(
            err.contains(
                "Style bundle 'temperature': style 'wide' sets both 'parameter' and 'parameters'"
            ),
            "got: {err}"
        );

        let err = load(r#"parameters = ["t", "t"]"#, "").unwrap_err();
        assert!(err.contains("lists parameter 't' twice"), "got: {err}");
        let err = load("", r#"parameters = ["t", " "]"#).unwrap_err();
        assert!(
            err.contains("has an empty entry in 'parameters'"),
            "got: {err}"
        );
    }

    #[test]
    fn extra_with_empty_parameter_rejected() {
        let tmp = TempDir::new().unwrap();
        let config_toml = r#"
[server]
host = "127.0.0.1"
port = 8000

[[style_bundles]]
id = "radar_multi"
[style_bundles.default]
colormap = "radar_dbz"

[[style_bundles.extras]]
name = "radar_fmi"
colormap = "radar_fmi"
parameter = ""
"#;
        let path = write_config(tmp.path(), "config.toml", config_toml);
        let err = ServerConfig::from_file(path.to_str().unwrap())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains(
                "Style bundle 'radar_multi': extra 'radar_fmi' has an empty 'parameter' field"
            ),
            "got: {err}"
        );
    }

    #[test]
    fn duplicate_extra_name_within_bundle_rejected() {
        // Two extras with the same name would silently overwrite each other
        // in build_styles' HashMap; catch at config load instead.
        let tmp = TempDir::new().unwrap();
        let config_toml = r#"
[server]
host = "127.0.0.1"
port = 8000

[[style_bundles]]
id = "radar_multi"
[style_bundles.default]
colormap = "radar_dbz"

[[style_bundles.extras]]
name = "radar_fmi"
colormap = "radar_fmi"

[[style_bundles.extras]]
name = "radar_fmi"
colormap = "radar_bookbinder"
"#;
        let path = write_config(tmp.path(), "config.toml", config_toml);
        let err = ServerConfig::from_file(path.to_str().unwrap())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("Style bundle 'radar_multi': duplicate extra name 'radar_fmi'"),
            "got: {err}"
        );
    }

    #[test]
    fn extra_named_default_rejected() {
        // Without this check, an extra named "default" would silently clobber
        // the bundle's default style when build_styles inserts the extras.
        let tmp = TempDir::new().unwrap();
        let config_toml = r#"
[server]
host = "127.0.0.1"
port = 8000

[[style_bundles]]
id = "radar_multi"
[style_bundles.default]
colormap = "radar_dbz"

[[style_bundles.extras]]
name = "default"
colormap = "radar_fmi"
"#;
        let path = write_config(tmp.path(), "config.toml", config_toml);
        let err = ServerConfig::from_file(path.to_str().unwrap())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("extra cannot be named 'default'"),
            "got: {err}"
        );
    }

    #[test]
    fn style_bundles_in_per_collection_file_rejected() {
        // [[style_bundles]] inside a collections_dir file is dropped silently
        // by CollectionConfig (no field). Without this hard error the user
        // would see a confusing "not defined" validation failure instead.
        let tmp = TempDir::new().unwrap();
        let collections_dir = tmp.path().join("collections.d");
        fs::create_dir(&collections_dir).unwrap();

        let config_toml = r#"
[server]
host = "127.0.0.1"
port = 8000
collections_dir = "collections.d"
"#;
        write_config(tmp.path(), "config.toml", config_toml);
        write_config(
            &collections_dir,
            "radar.toml",
            r#"
id = "radar"
title = "Radar"
description = "Radar"

[[style_bundles]]
id = "radar_multi"
[style_bundles.default]
colormap = "radar_dbz"
"#,
        );

        let path = tmp.path().join("config.toml");
        let err = ServerConfig::from_file(path.to_str().unwrap())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("radar.toml: [[style_bundles]] is not allowed in per-collection files"),
            "got: {err}"
        );
    }

    /// `[discovery]` (#1356): a collection's topic and record parse
    /// validated, the catalogue is server-wide, and each is a load error
    /// when malformed or out of place.
    #[test]
    fn discovery_settings_load_and_validate() {
        let tmp = TempDir::new().unwrap();
        let collections_dir = tmp.path().join("collections.d");
        fs::create_dir(&collections_dir).unwrap();
        let load = |top: &str, collection: &str| {
            write_config(
                tmp.path(),
                "config.toml",
                &format!(
                    "[server]\nhost = \"127.0.0.1\"\nport = 8000\n\
                     collections_dir = \"collections.d\"\n{top}"
                ),
            );
            write_config(
                &collections_dir,
                "nwp.toml",
                &format!("id = \"nwp\"\ntitle = \"NWP\"\ndescription = \"\"\n{collection}"),
            );
            let path = tmp.path().join("config.toml");
            ServerConfig::from_file(path.to_str().unwrap()).map(|(config, _)| config)
        };
        let error = |top: &str, collection: &str| load(top, collection).unwrap_err().to_string();

        let config = load(
            "[discovery]\ncatalogue = \"https://gdc.example.org/\"\n",
            "[discovery]\nwis2_topic = \"weather/prediction\"\n\
             wcmp2_record = \"urn:wmo:md:int-ecmwf:aifs:oper:forecast\"\n",
        )
        .unwrap();
        let discovery = config.collections[0].discovery.as_ref().unwrap();
        assert_eq!(
            discovery.wis2_topic.as_ref().map(|t| t.as_str()),
            Some("weather/prediction")
        );
        assert_eq!(
            discovery.wcmp2_record.as_ref().map(|r| r.as_str()),
            Some("urn:wmo:md:int-ecmwf:aifs:oper:forecast")
        );
        assert_eq!(
            config.discovery(Default::default()).catalogue().as_str(),
            "https://gdc.example.org"
        );
        // Without the top-level table, records resolve in the default GDC.
        let config = load("", "").unwrap();
        assert!(config.collections[0].discovery.is_none());
        assert_eq!(
            config.discovery(Default::default()).catalogue().as_str(),
            crate::discovery::DEFAULT_CATALOGUE
        );

        let unknown = error("", "[discovery]\nwis2_topic = \"weather/predictions\"\n");
        assert!(
            unknown.contains("nwp.toml")
                && unknown.contains("unknown level 'predictions' below 'weather'"),
            "{unknown}"
        );
        let urn = error("", "[discovery]\nwcmp2_record = \"aifs\"\n");
        assert!(urn.contains("WCMP2 record id 'aifs'"), "{urn}");
        let per_collection = error("", "[discovery]\ncatalogue = \"https://gdc.example.org\"\n");
        assert!(
            per_collection
                .contains("nwp.toml: [discovery] catalogue is not allowed in per-collection files"),
            "{per_collection}"
        );
        let scheme = error("[discovery]\ncatalogue = \"ftp://gdc.example.org\"\n", "");
        assert!(
            scheme.contains("catalogue 'ftp://gdc.example.org' must be an http(s) URL"),
            "{scheme}"
        );
        // The tables hold only their own keys.
        let misplaced = error("[discovery]\nwis2_topic = \"weather\"\n", "");
        assert!(
            misplaced.contains("unknown field `wis2_topic`"),
            "{misplaced}"
        );
        let inline: Result<ServerConfig, _> = toml::from_str(
            "[server]\nhost = \"h\"\nport = 1\n[[collections]]\nid = \"c\"\ntitle = \"\"\n\
             description = \"\"\n[collections.discovery]\ncatalogue = \"https://x\"\n",
        );
        assert!(inline
            .unwrap_err()
            .to_string()
            .contains("unknown field `catalogue`"),);
    }

    /// `[memory]` (#1312): `total_mb` and `mode` load, `mode` `report`
    /// unless set; `total_mb` under 256, an unknown mode or key, or the
    /// table in a collection file is a load error.
    #[test]
    fn memory_settings_load_and_validate() {
        let tmp = TempDir::new().unwrap();
        let collections_dir = tmp.path().join("collections.d");
        fs::create_dir(&collections_dir).unwrap();
        let load = |top: &str, collection: &str| {
            write_config(
                tmp.path(),
                "config.toml",
                &format!(
                    "[server]\nhost = \"127.0.0.1\"\nport = 8000\n\
                     collections_dir = \"collections.d\"\n{top}"
                ),
            );
            write_config(
                &collections_dir,
                "nwp.toml",
                &format!("id = \"nwp\"\ntitle = \"NWP\"\ndescription = \"\"\n{collection}"),
            );
            let path = tmp.path().join("config.toml");
            ServerConfig::from_file(path.to_str().unwrap()).map(|(config, _)| config)
        };
        let error = |top: &str, collection: &str| load(top, collection).unwrap_err().to_string();

        let config = load("[memory]\ntotal_mb = 4096\n", "").unwrap();
        assert_eq!(
            config.memory,
            Some(MemoryConfig {
                total_mb: Some(4096),
                mode: MemoryMode::Report,
                elastic: ElasticMode::Report,
                caches: BTreeMap::new(),
            })
        );
        assert_eq!(load("", "").unwrap().memory, None);
        assert_eq!(
            load("[memory]\n", "").unwrap().memory,
            Some(MemoryConfig::default())
        );
        assert_eq!(MemoryConfig::default().mode, MemoryMode::Report);
        assert!(load("[memory]\ntotal_mb = 256\n", "").is_ok());
        let low = error("[memory]\ntotal_mb = 255\n", "");
        assert!(
            low.contains("[memory] total_mb must be at least 256 (got 255)"),
            "{low}"
        );
        for (mode, expected) in [("report", MemoryMode::Report), ("auto", MemoryMode::Auto)] {
            let config = load(&format!("[memory]\nmode = \"{mode}\"\n"), "").unwrap();
            assert_eq!(config.memory.unwrap().mode, expected, "{mode}");
            assert_eq!(expected.as_str(), mode);
        }
        for mode in ["Auto", "apply", ""] {
            let unknown = error(&format!("[memory]\nmode = \"{mode}\"\n"), "");
            assert!(
                unknown.contains(&format!("unknown variant `{mode}`"))
                    && unknown.contains("expected `report` or `auto`"),
                "{unknown}"
            );
        }
        let unknown = error("[memory]\napply = true\n", "");
        assert!(unknown.contains("unknown field `apply`"), "{unknown}");
        // #1314: `[memory] elastic`, report by default.
        assert_eq!(MemoryConfig::default().elastic, ElasticMode::Report);
        for (elastic, expected) in [
            ("off", ElasticMode::Off),
            ("report", ElasticMode::Report),
            ("apply", ElasticMode::Apply),
        ] {
            let config = load(&format!("[memory]\nelastic = \"{elastic}\"\n"), "").unwrap();
            assert_eq!(config.memory.unwrap().elastic, expected, "{elastic}");
            assert_eq!(expected.as_str(), elastic);
        }
        for elastic in ["Apply", "on", ""] {
            let unknown = error(&format!("[memory]\nelastic = \"{elastic}\"\n"), "");
            assert!(
                unknown.contains(&format!("unknown variant `{elastic}`"))
                    && unknown.contains("expected one of `off`, `report`, `apply`"),
                "{unknown}"
            );
        }
        for elastic in [ElasticMode::Off, ElasticMode::Report, ElasticMode::Apply] {
            assert_eq!(elastic.under(MemoryMode::Auto), elastic);
            assert_eq!(elastic.under(MemoryMode::Report), ElasticMode::Off);
        }
        let per_collection = error("", "[memory]\nelastic = \"apply\"\n");
        assert!(
            per_collection.contains("not allowed in per-collection files"),
            "{per_collection}"
        );
        let per_collection = error("", "[memory]\ntotal_mb = 4096\n");
        assert!(
            per_collection.contains(
                "nwp.toml: [memory] and [memory.caches] are not allowed in per-collection files"
            ),
            "{per_collection}"
        );
        // #1313: [memory.caches] too, never silently dropped.
        let per_collection = error("", "[memory.caches]\nmetatile = 4096\n");
        assert!(
            per_collection.contains(
                "nwp.toml: [memory] and [memory.caches] are not allowed in per-collection files"
            ),
            "{per_collection}"
        );
    }

    /// #1313: `[memory.caches]` takes a number of MiB or `{ min, max }` per
    /// key; a reversed or empty range is a load error naming the key. Key
    /// names are the server's to check (its key table lives in ds-cache).
    #[test]
    fn memory_caches_take_a_size_or_a_range() {
        let load = |body: &str| {
            let tmp = TempDir::new().unwrap();
            let path = tmp.path().join("config.toml");
            std::fs::write(
                &path,
                format!("[server]\nhost = \"127.0.0.1\"\nport = 8000\n{body}"),
            )
            .unwrap();
            ServerConfig::from_file(path.to_str().unwrap()).map(|(config, _)| config)
        };
        let config =
            load("[memory.caches]\nmetatile = 8192\npvol_pixel = { min = 2048, max = 8192 }\n")
                .unwrap();
        let caches = config.memory.unwrap().caches;
        assert_eq!(caches["metatile"], CacheSize::Mib(8192));
        assert_eq!(
            caches["pvol_pixel"],
            CacheSize::Range {
                min: 2048,
                max: 8192
            }
        );
        let reversed = load("[memory.caches]\npvol_pixel = { min = 9, max = 8 }\n")
            .unwrap_err()
            .to_string();
        assert!(
            reversed.contains("[memory.caches] pvol_pixel: min (9) must not be above max (8)"),
            "{reversed}"
        );
        let unit = load("[memory.caches]\nmetatile = \"8G\"\n")
            .unwrap_err()
            .to_string();
        assert!(unit.contains("a size in MiB"), "{unit}");
    }

    /// #1313 review: a range from 0 is a load error, on every key: on the
    /// GRIB message cache, whose default is 0, it would build no cache,
    /// which the plan never turns on.
    #[test]
    fn a_range_from_zero_is_a_load_error() {
        let error = grib_collection(
            "data_path = \"testdata/grib-local\"\nmessage_cache_mb = { min = 0, max = 2048 }\n",
        )
        .validate()
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("Collection 'c': [grib] message_cache_mb: min must be at least 1 MiB"),
            "{error}"
        );
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(
            &path,
            "[server]\nhost = \"127.0.0.1\"\nport = 8000\n\
             [memory.caches]\npvol_pixel = { min = 0, max = 8 }\n",
        )
        .unwrap();
        let error = ServerConfig::from_file(path.to_str().unwrap())
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("[memory.caches] pvol_pixel: min must be at least 1 MiB"),
            "{error}"
        );
    }

    /// #1313: every per-collection size key takes the same two forms, and a
    /// bad range is a load error naming the collection and key.
    #[test]
    fn per_collection_size_keys_take_a_size_or_a_range() {
        let range = CacheSize::Range { min: 64, max: 512 };
        let grib = grib_collection(
            "data_path = \"testdata/grib-local\"\ngrid_cache_mb = { min = 64, max = 512 }\n\
             message_cache_mb = { min = 64, max = 512 }\n\
             point_index_cache_mb = { min = 64, max = 512 }\n",
        );
        grib.validate().unwrap();
        let config = grib.collections[0].grib.as_ref().unwrap();
        assert_eq!(config.grid_cache_mb, Some(range));
        assert_eq!(config.effective_grid_cache_mb(), 256);
        assert_eq!(config.effective_message_cache_mb(), 64, "0 clamped");
        assert_eq!(config.effective_point_index_cache_mb(), 64, "16 clamped");
        let zarr = zarr_collection(
            "data_path = \"x\"\ncache_mb = { min = 1, max = 2 }\n\
             [collections.zarr.icechunk]\ndecoded_cache_mb = { min = 300, max = 400 }\n",
        );
        zarr.validate().unwrap();
        let config = zarr.collections[0].zarr.as_ref().unwrap();
        assert_eq!(config.effective_cache_mb(), 2);
        assert_eq!(
            config
                .icechunk
                .as_ref()
                .unwrap()
                .effective_decoded_cache_mb(),
            300
        );
        let bad = grib_collection(
            "data_path = \"testdata/grib-local\"\nmessage_cache_mb = { min = 8, max = 4 }\n",
        )
        .validate()
        .unwrap_err()
        .to_string();
        assert!(
            bad.contains("[grib] message_cache_mb: min (8) must not be above max (4)"),
            "{bad}"
        );
    }

    #[test]
    fn wms_without_colormap_or_bundle_defaults_to_none() {
        // Verifies the Option<String> migration: omitting `colormap` no longer
        // forces a default at parse time — the default "viridis" is applied
        // later by ds-render's StyleContext resolution. Previously this field was a
        // required String with a serde default.
        let tmp = TempDir::new().unwrap();
        let config_toml = r#"
[server]
host = "127.0.0.1"
port = 8000

[[collections]]
id = "x"
title = "X"
description = "X"

[collections.wms]
"#;
        let path = write_config(tmp.path(), "config.toml", config_toml);
        let (config, _) = ServerConfig::from_file(path.to_str().unwrap()).unwrap();
        let wms = config.collections[0].wms.as_ref().unwrap();
        assert_eq!(wms.colormap, None);
        assert_eq!(wms.style_bundle, None);
        // No webp_quality: WebP stays lossless.
        assert_eq!(wms.webp_quality, None);
        assert_eq!(config.collections[0].webp_quality(), None);
    }

    /// #1010, #1028: the rendered-image cache defaults to 256 MB. Both the
    /// `[server]` key and the deprecated `[wms]` key parse, and an unset one
    /// stays distinguishable from a set one.
    #[test]
    fn rendered_cache_mb_keys_parse_and_default_to_unset() {
        assert_eq!(DEFAULT_RENDERED_CACHE_MB, 256);
        let cfg = collection_with("[collections.wms]\n");
        assert_eq!(cfg.server.rendered_cache_mb, None);
        assert_eq!(
            cfg.collections[0].wms.as_ref().unwrap().rendered_cache_mb,
            None
        );
        assert_eq!(cfg.rendered_cache_mb(), (DEFAULT_RENDERED_CACHE_MB, vec![]));
        let cfg = collection_with("[collections.wms]\nrendered_cache_mb = 512\n");
        let wms = cfg.collections[0].wms.as_ref().unwrap();
        assert_eq!(wms.rendered_cache_mb, Some(512));
        assert_eq!(
            ServerConfig::default_for_auto().server.rendered_cache_mb,
            None
        );

        let cfg: ServerConfig =
            toml::from_str("[server]\nhost=\"127.0.0.1\"\nport=8000\nrendered_cache_mb = 64\n")
                .unwrap();
        assert_eq!(cfg.server.rendered_cache_mb, Some(64));
        assert_eq!(cfg.rendered_cache_mb(), (64, vec![]));
    }

    /// A collection serving `apis`, with `[wms] rendered_cache_mb = mb` when
    /// `mb` is set.
    fn cache_keyed(id: &str, apis: &[&str], mb: Option<u64>) -> CollectionConfig {
        let wms = mb.map_or_else(String::new, |mb| {
            format!("[wms]\nrendered_cache_mb = {mb}\n")
        });
        toml::from_str(&format!(
            "id = \"{id}\"\ntitle = \"t\"\ndescription = \"d\"\napis = {apis:?}\n{wms}"
        ))
        .unwrap()
    }

    /// #1028: the first `[wms]` block found once sized the cache, out of a
    /// HashMap, so the size could change between boots. The largest wins
    /// now, whatever the order.
    #[test]
    fn rendered_cache_mb_does_not_depend_on_collection_order() {
        let a = cache_keyed("a", &["wms"], Some(128));
        let b = cache_keyed("b", &["maps"], Some(512));
        let c = cache_keyed("c", &["wms", "tiles"], Some(256));
        let forward = select_rendered_cache_mb(None, &[a.clone(), b.clone(), c.clone()]);
        assert_eq!(forward.0, 512);
        for order in [
            [c.clone(), b.clone(), a.clone()],
            [b.clone(), a.clone(), c.clone()],
            [a.clone(), c.clone(), b.clone()],
        ] {
            assert_eq!(select_rendered_cache_mb(None, &order), forward);
        }
    }

    /// #1306: the plan names the key the rendered cache's size came from,
    /// as `select_rendered_cache_mb` chose it.
    #[test]
    fn rendered_cache_key_names_the_chosen_key() {
        let config = |server: Option<u64>, collections: Vec<CollectionConfig>| {
            let mut config = ServerConfig::default_for_auto();
            config.server.rendered_cache_mb = server;
            config.collections = collections;
            config
        };
        assert_eq!(config(None, vec![]).rendered_cache_key(), None);
        // A collection that serves no map API does not size it.
        let edr_only = cache_keyed("edr", &["edr"], Some(512));
        assert_eq!(
            config(None, vec![edr_only.clone()]).rendered_cache_key(),
            None
        );
        let wms = cache_keyed("a", &["wms"], Some(512));
        assert_eq!(
            config(None, vec![edr_only, wms.clone()]).rendered_cache_key(),
            Some("[wms] rendered_cache_mb")
        );
        assert_eq!(
            config(Some(64), vec![wms]).rendered_cache_key(),
            Some("[server] rendered_cache_mb")
        );
    }

    #[test]
    fn server_rendered_cache_mb_wins_over_collection_keys() {
        let collections = [
            cache_keyed("a", &["wms"], Some(512)),
            cache_keyed("b", &["tiles"], Some(1024)),
            cache_keyed("plain", &["wms"], None),
        ];
        let (mb, warnings) = select_rendered_cache_mb(Some(64), &collections);
        assert_eq!(mb, 64);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("ignored") && warnings[0].contains("collections 'a', 'b'"),
            "{warnings:?}"
        );
        // Zero is a size too: it disables the cache, whatever the collections say.
        assert_eq!(select_rendered_cache_mb(Some(0), &collections).0, 0);
        // No collection key, nothing to warn about.
        let plain = [cache_keyed("plain", &["wms"], None)];
        assert_eq!(select_rendered_cache_mb(Some(64), &plain), (64, vec![]));
    }

    #[test]
    fn largest_collection_rendered_cache_mb_wins_without_server_key() {
        let (mb, warnings) = select_rendered_cache_mb(
            None,
            &[
                cache_keyed("small", &["wms"], Some(128)),
                cache_keyed("large", &["maps"], Some(512)),
                cache_keyed("plain", &["wms"], None),
            ],
        );
        assert_eq!(mb, 512);
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(
            warnings[0].contains("deprecated")
                && warnings[0].contains("[server] rendered_cache_mb")
                && warnings[0].contains("collections 'large', 'small'"),
            "{warnings:?}"
        );
        assert!(
            warnings[1].contains("128, 512 MB") && warnings[1].contains("the largest, 512 MB"),
            "{warnings:?}"
        );

        // Agreeing blocks: only the deprecation notice.
        let (mb, warnings) = select_rendered_cache_mb(
            None,
            &[
                cache_keyed("a", &["wms"], Some(128)),
                cache_keyed("b", &["maps"], Some(128)),
            ],
        );
        assert_eq!(mb, 128);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("deprecated"), "{warnings:?}");
    }

    #[test]
    fn tiles_only_collection_rendered_cache_mb_counts() {
        let (mb, warnings) = select_rendered_cache_mb(
            None,
            &[
                cache_keyed("wms", &["wms"], None),
                cache_keyed("tiles", &["tiles"], Some(1024)),
            ],
        );
        assert_eq!(mb, 1024);
        assert!(warnings[0].contains("collection 'tiles'"), "{warnings:?}");
        // A collection serving none of WMS, Maps or Tiles renders no images.
        let edr = [cache_keyed("edr", &["edr"], Some(1024))];
        assert_eq!(
            select_rendered_cache_mb(None, &edr),
            (DEFAULT_RENDERED_CACHE_MB, vec![])
        );
    }

    #[test]
    fn no_rendered_cache_mb_anywhere_gives_the_default() {
        assert_eq!(
            select_rendered_cache_mb(None, &[]),
            (DEFAULT_RENDERED_CACHE_MB, vec![])
        );
        let plain = [
            cache_keyed("a", &["wms", "maps", "tiles"], None),
            cache_keyed("b", &["edr"], None),
        ];
        assert_eq!(
            select_rendered_cache_mb(None, &plain),
            (DEFAULT_RENDERED_CACHE_MB, vec![])
        );
    }

    #[test]
    fn rendered_cache_mb_warning_shortens_a_long_collection_list() {
        let many: Vec<CollectionConfig> = (1..=7)
            .map(|i| cache_keyed(&format!("c{i}"), &["wms"], Some(256)))
            .collect();
        let (_, warnings) = select_rendered_cache_mb(None, &many);
        assert!(
            warnings[0].contains("collections 'c1', 'c2', 'c3', 'c4', 'c5' and 2 more"),
            "{warnings:?}"
        );
    }

    #[test]
    fn wms_webp_quality_accepts_1_to_100() {
        for quality in [1u8, 80, 100] {
            let cfg = collection_with(&format!("[collections.wms]\nwebp_quality = {quality}\n"));
            cfg.validate().unwrap();
            assert_eq!(cfg.collections[0].webp_quality(), Some(quality));
        }
        // No [wms] block at all: no default.
        let bare = collection_with("");
        bare.validate().unwrap();
        assert_eq!(bare.collections[0].webp_quality(), None);
    }

    #[test]
    fn wms_webp_quality_out_of_range_is_a_load_error() {
        for quality in [0u8, 101, 255] {
            let err = collection_with(&format!("[collections.wms]\nwebp_quality = {quality}\n"))
                .validate()
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("[wms] webp_quality must be an integer from 1 to 100")
                    && err.contains(&format!("got {quality}")),
                "{err}"
            );
        }
        // Beyond u8, negative, or not an integer: the TOML itself is rejected.
        for bad in ["256", "-1", "80.5", "\"80\""] {
            let toml = format!(
                "[server]\nhost=\"127.0.0.1\"\nport=8000\n\n[[collections]]\nid=\"c\"\n\
                 title=\"t\"\ndescription=\"d\"\n[collections.wms]\nwebp_quality = {bad}\n"
            );
            assert!(toml::from_str::<ServerConfig>(&toml).is_err(), "{bad}");
        }
    }

    // ---- postgis ------------------------------------------------------------

    fn nexus_postgis_toml() -> &'static str {
        r#"
[server]
host = "127.0.0.1"
port = 8000

[[collections]]
id = "nexus-obs"
title = "Nexus Observations"
description = "FMI nexus weather observations"
engine_type = "postgis"
apis = ["edr", "features"]

[collections.postgis]
dsn_env = "NEXUS_DSN"

[collections.postgis.stations]
table = "weather.stations"
id_col = "wigos_id"
label_col = "name"
geom_col = "the_geom"
property_cols = ["territory"]

[collections.postgis.observations]
shape = "per_parameter"
station_fk_col = "wigos_id"
time_col = "time"
time_col_tz = "UTC"
value_col = "value"
geom_col = "the_geom"

[[collections.postgis.observations.tables]]
parameter = "t2m"
table = "weather.air_temperature"

[[collections.postgis.observations.tables]]
parameter = "ws_10m"
table = "weather.wind_speed"

[[collections.postgis.parameters]]
name = "t2m"
label = "2 m air temperature"
unit = "°C"
observed_property = "air_temperature"

[[collections.postgis.parameters]]
name = "ws_10m"
label = "10 m wind speed"
unit = "m/s"
observed_property = "wind_speed"
"#
    }

    #[test]
    fn postgis_nexus_per_parameter_parses_clean() {
        let tmp = TempDir::new().unwrap();
        let path = write_config(tmp.path(), "config.toml", nexus_postgis_toml());
        let (config, _) = ServerConfig::from_file(path.to_str().unwrap()).unwrap();
        let c = &config.collections[0];
        assert_eq!(c.engine_type, "postgis");
        let pg = c.postgis.as_ref().unwrap();
        assert_eq!(pg.dsn_env, "NEXUS_DSN");
        assert_eq!(pg.observations.shape, "per_parameter");
        assert_eq!(pg.observations.tables.len(), 2);
        assert_eq!(pg.parameters.len(), 2);
        // Absent ⇒ the engine applies POSTGIS_DEFAULT_MAX_LOCATIONS.
        assert_eq!(pg.max_locations, None);
    }

    /// #1061: `max_locations` is read from `[postgis]` and bounded at load:
    /// 1 ..= the hard ceiling.
    #[test]
    fn postgis_max_locations_validated_at_load() {
        let with = |value: &str| {
            nexus_postgis_toml().replace(
                "dsn_env = \"NEXUS_DSN\"",
                &format!("dsn_env = \"NEXUS_DSN\"\nmax_locations = {value}"),
            )
        };
        let load = |toml: &str| {
            let tmp = TempDir::new().unwrap();
            let path = write_config(tmp.path(), "config.toml", toml);
            ServerConfig::from_file(path.to_str().unwrap()).map(|(config, _)| config)
        };

        for ok in [
            1,
            POSTGIS_DEFAULT_MAX_LOCATIONS,
            POSTGIS_MAX_LOCATIONS_CEILING,
        ] {
            let config = load(&with(&ok.to_string())).unwrap();
            let pg = config.collections[0].postgis.as_ref().unwrap();
            assert_eq!(pg.max_locations, Some(ok));
        }

        let err = load(&with("0")).unwrap_err().to_string();
        assert!(err.contains("max_locations must be > 0"), "got: {err}");

        let over = (POSTGIS_MAX_LOCATIONS_CEILING + 1).to_string();
        let err = load(&with(&over)).unwrap_err().to_string();
        assert!(
            err.contains(&format!(
                "max_locations {over} exceeds the hard ceiling {POSTGIS_MAX_LOCATIONS_CEILING}"
            )),
            "got: {err}"
        );

        // A negative count is not a usize: rejected by the parser.
        assert!(load(&with("-5")).is_err());
    }

    /// #1210: `valid_range` and `missing_values` are optional, read as
    /// numbers (TOML integers included) and bounded at load: two finite
    /// numbers with `min <= max`, at most 16 finite sentinels.
    #[test]
    fn postgis_parameter_value_filter_validated_at_load() {
        let with = |lines: &str| {
            nexus_postgis_toml().replace(
                "observed_property = \"air_temperature\"",
                &format!("observed_property = \"air_temperature\"\n{lines}"),
            )
        };
        let load = |toml: &str| {
            let tmp = TempDir::new().unwrap();
            let path = write_config(tmp.path(), "config.toml", toml);
            ServerConfig::from_file(path.to_str().unwrap()).map(|(config, _)| config)
        };

        let config = load(nexus_postgis_toml()).unwrap();
        let p = &config.collections[0].postgis.as_ref().unwrap().parameters[0];
        assert_eq!(p.valid_range, None);
        assert!(p.missing_values.is_empty());

        let config = load(&with(
            "valid_range = [-80, 60.5]\nmissing_values = [-32766, -9999.5]",
        ))
        .unwrap();
        let pg = config.collections[0].postgis.as_ref().unwrap();
        assert_eq!(pg.parameters[0].valid_range, Some(vec![-80.0, 60.5]));
        assert_eq!(pg.parameters[0].missing_values, vec![-32766.0, -9999.5]);
        // The other parameter is untouched.
        assert_eq!(pg.parameters[1].valid_range, None);
        // A single-value range is valid.
        assert!(load(&with("valid_range = [0, 0]")).is_ok());
        let sixteen = vec!["-1"; POSTGIS_MAX_MISSING_VALUES].join(", ");
        assert!(load(&with(&format!("missing_values = [{sixteen}]"))).is_ok());

        let seventeen = vec!["-1"; POSTGIS_MAX_MISSING_VALUES + 1].join(", ");
        for (lines, expected) in [
            (
                "valid_range = [60, -80]".to_string(),
                "parameter 't2m' valid_range [60, -80] has its minimum above its maximum",
            ),
            (
                "valid_range = [nan, 1]".to_string(),
                "parameter 't2m' valid_range [NaN, 1] must be two finite numbers",
            ),
            (
                "valid_range = [-inf, 1]".to_string(),
                "valid_range [-inf, 1] must be two finite numbers",
            ),
            (
                format!("missing_values = [{seventeen}]"),
                "parameter 't2m' missing_values lists 17 values, at most 16",
            ),
            (
                "missing_values = [-32766, inf]".to_string(),
                "missing_values entry inf is not a finite number",
            ),
        ] {
            let err = load(&with(&lines)).unwrap_err().to_string();
            assert!(err.contains(expected), "{lines}: {err}");
        }
        // Not a pair.
        for (lines, expected) in [
            (
                "valid_range = [1]",
                "valid_range must be two numbers [min, max], got 1",
            ),
            (
                "valid_range = [1, 2, 3]",
                "valid_range must be two numbers [min, max], got 3",
            ),
            (
                "valid_range = []",
                "valid_range must be two numbers [min, max], got 0",
            ),
        ] {
            let err = load(&with(lines)).unwrap_err().to_string();
            assert!(err.contains(expected), "{lines}: {err}");
        }
        assert!(load(&with("valid_range = [\"0\", 1]")).is_err());
    }

    /// #1061: the events shape has no location list, so the knob would do
    /// nothing there — rejected rather than silently ignored.
    #[test]
    fn postgis_events_rejects_max_locations() {
        let tmp = TempDir::new().unwrap();
        let toml = lightning_events_toml().replace(
            "dsn_env = \"NEXUS_DSN\"",
            "dsn_env = \"NEXUS_DSN\"\nmax_locations = 1000",
        );
        let path = write_config(tmp.path(), "config.toml", &toml);
        let err = ServerConfig::from_file(path.to_str().unwrap())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("max_locations is not valid for observations.shape 'events'"),
            "got: {err}"
        );
    }

    fn lightning_events_toml() -> &'static str {
        r#"
[server]
host = "127.0.0.1"
port = 8000

[[collections]]
id = "lightning"
title = "Lightning strikes"
description = "Lightning detection network events"
engine_type = "postgis"
apis = ["edr"]

[collections.postgis]
dsn_env = "NEXUS_DSN"

[collections.postgis.observations]
shape = "events"
table = "public.lightning"
time_col = "time"
time_col_tz = "UTC"
geom_col = "the_geom"
id_col = "id"
default_datetime = "PT1H"
extent_bbox = [4.0, 54.0, 42.0, 72.0]

[[collections.postgis.parameters]]
name = "peak_current"
label = "Peak current"
unit = "kA"
observed_property = "peak_current"

[[collections.postgis.parameters]]
name = "multiplicity"
label = "Multiplicity"
unit = "1"
"#
    }

    #[test]
    fn postgis_events_shape_parses_clean() {
        let tmp = TempDir::new().unwrap();
        let path = write_config(tmp.path(), "config.toml", lightning_events_toml());
        let (config, _) = ServerConfig::from_file(path.to_str().unwrap()).unwrap();
        let pg = config.collections[0].postgis.as_ref().unwrap();
        assert_eq!(pg.observations.shape, "events");
        assert_eq!(pg.observations.id_col.as_deref(), Some("id"));
        assert_eq!(pg.observations.default_datetime.as_deref(), Some("PT1H"));
        assert_eq!(pg.observations.extent_bbox, Some([4.0, 54.0, 42.0, 72.0]));
    }

    #[test]
    fn postgis_events_rejects_stations_block() {
        let tmp = TempDir::new().unwrap();
        let toml = format!(
            "{}\n[collections.postgis.stations]\ntable = \"weather.stations\"\nid_col = \"id\"\nlabel_col = \"name\"\ngeom_col = \"the_geom\"\n",
            lightning_events_toml()
        );
        let path = write_config(tmp.path(), "config.toml", &toml);
        let err = ServerConfig::from_file(path.to_str().unwrap())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("does not use a [postgis.stations]"),
            "got: {err}"
        );
    }

    #[test]
    fn postgis_events_requires_id_col() {
        let tmp = TempDir::new().unwrap();
        let toml = lightning_events_toml().replace("id_col = \"id\"\n", "");
        let path = write_config(tmp.path(), "config.toml", &toml);
        let err = ServerConfig::from_file(path.to_str().unwrap())
            .unwrap_err()
            .to_string();
        assert!(err.contains("requires observations.id_col"), "got: {err}");
    }

    #[test]
    fn postgis_events_rejects_station_fk_col() {
        let tmp = TempDir::new().unwrap();
        let toml = lightning_events_toml().replace(
            "time_col = \"time\"\n",
            "time_col = \"time\"\nstation_fk_col = \"nope\"\n",
        );
        let path = write_config(tmp.path(), "config.toml", &toml);
        let err = ServerConfig::from_file(path.to_str().unwrap())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("station_fk_col is not valid for shape 'events'"),
            "got: {err}"
        );
    }

    #[test]
    fn postgis_events_rejects_invalid_coverage_bbox() {
        for coverage in [
            "[42.0, 54.0, 4.0, 72.0]",
            "[4.0, -91.0, 42.0, 72.0]",
            "[nan, 54.0, 42.0, 72.0]",
        ] {
            let tmp = TempDir::new().unwrap();
            let toml = lightning_events_toml().replace(
                "extent_bbox =",
                &format!("coverage_bbox = {coverage}\nextent_bbox ="),
            );
            let path = write_config(tmp.path(), "config.toml", &toml);
            let error = ServerConfig::from_file(path.to_str().unwrap())
                .unwrap_err()
                .to_string();
            assert!(error.contains("coverage_bbox"), "{error}");
        }
    }

    #[test]
    fn postgis_events_rejects_inverted_extent_bbox() {
        let tmp = TempDir::new().unwrap();
        let toml = lightning_events_toml().replace(
            "extent_bbox = [4.0, 54.0, 42.0, 72.0]",
            "extent_bbox = [42.0, 54.0, 4.0, 72.0]",
        );
        let path = write_config(tmp.path(), "config.toml", &toml);
        let err = ServerConfig::from_file(path.to_str().unwrap())
            .unwrap_err()
            .to_string();
        assert!(err.contains("extent_bbox"), "got: {err}");
    }

    #[test]
    fn postgis_events_rejects_bad_default_datetime() {
        let tmp = TempDir::new().unwrap();
        let toml = lightning_events_toml().replace(
            "default_datetime = \"PT1H\"",
            "default_datetime = \"garbage\"",
        );
        let path = write_config(tmp.path(), "config.toml", &toml);
        let err = ServerConfig::from_file(path.to_str().unwrap())
            .unwrap_err()
            .to_string();
        assert!(err.contains("default_datetime"), "got: {err}");
    }

    #[test]
    fn postgis_events_rejects_invalid_source_key_identifier() {
        let tmp = TempDir::new().unwrap();
        let toml = lightning_events_toml().replace(
            "name = \"peak_current\"",
            "name = \"peak_current\"\nsource_key = \"bad name; drop\"",
        );
        let path = write_config(tmp.path(), "config.toml", &toml);
        let err = ServerConfig::from_file(path.to_str().unwrap())
            .unwrap_err()
            .to_string();
        assert!(err.contains("not a valid SQL identifier"), "got: {err}");
    }

    #[test]
    fn postgis_station_shape_rejects_events_only_fields() {
        let tmp = TempDir::new().unwrap();
        let toml = nexus_postgis_toml().replace(
            "shape = \"per_parameter\"\n",
            "shape = \"per_parameter\"\nid_col = \"id\"\n",
        );
        let path = write_config(tmp.path(), "config.toml", &toml);
        let err = ServerConfig::from_file(path.to_str().unwrap())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("id_col is only valid for observations.shape 'events'"),
            "got: {err}"
        );
    }

    /// #503: an events collection serves Features, alone or beside EDR and
    /// the map APIs; an API it has no surface for is still a load error.
    #[test]
    fn postgis_events_allows_features_and_rejects_other_apis() {
        let tmp = TempDir::new().unwrap();
        for apis in [
            "[\"features\"]",
            "[\"edr\", \"features\"]",
            "[\"edr\", \"features\", \"wms\", \"maps\", \"tiles\"]",
        ] {
            let toml =
                lightning_events_toml().replace("apis = [\"edr\"]", &format!("apis = {apis}"));
            let path = write_config(tmp.path(), "config.toml", &toml);
            let (config, _) = ServerConfig::from_file(path.to_str().unwrap())
                .unwrap_or_else(|e| panic!("apis = {apis}: {e}"));
            assert!(config.collections[0].apis.contains(&"features".to_string()));
        }
        let toml =
            lightning_events_toml().replace("apis = [\"edr\"]", "apis = [\"edr\", \"3dtiles\"]");
        let path = write_config(tmp.path(), "config.toml", &toml);
        let err = ServerConfig::from_file(path.to_str().unwrap())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("'3dtiles' is not supported for observations.shape 'events'"),
            "got: {err}"
        );
    }

    #[test]
    fn postgis_events_allows_map_apis() {
        let tmp = TempDir::new().unwrap();
        let toml = lightning_events_toml().replace(
            "apis = [\"edr\"]",
            "apis = [\"edr\", \"wms\", \"maps\", \"tiles\"]",
        );
        let path = write_config(tmp.path(), "config.toml", &toml);
        let (config, _) = ServerConfig::from_file(path.to_str().unwrap()).unwrap();
        assert!(config.collections[0].apis.contains(&"wms".to_string()));
    }

    /// #1063: station shapes serve the map APIs, with or without a
    /// `[postgis.map]` section.
    #[test]
    fn postgis_station_shape_allows_map_apis() {
        let tmp = TempDir::new().unwrap();
        let toml = nexus_postgis_toml().replace(
            "apis = [\"edr\", \"features\"]",
            "apis = [\"edr\", \"wms\", \"maps\", \"tiles\"]",
        );
        let path = write_config(tmp.path(), "config.toml", &toml);
        let (config, _) = ServerConfig::from_file(path.to_str().unwrap()).unwrap();
        assert!(config.collections[0].apis.contains(&"wms".to_string()));
        assert_eq!(config.collections[0].postgis.as_ref().unwrap().map, None);

        let toml = format!(
            "{toml}\n[collections.postgis.map]\nmax_age = \"PT30M\"\nmarker_size = 8\ndraw_missing = true\ntime_step = \"PT5M\"\n"
        );
        let path = write_config(tmp.path(), "config.toml", &toml);
        let (config, _) = ServerConfig::from_file(path.to_str().unwrap()).unwrap();
        let map = config.collections[0].postgis.as_ref().unwrap().map.clone();
        assert_eq!(
            map,
            Some(StationMapConfig {
                max_age: Some("PT30M".into()),
                marker_size: Some(8),
                draw_missing: Some(true),
                time_step: Some("PT5M".into()),
            })
        );
    }

    /// #1063: `[postgis.map]` is bounded at load, needs a map API, and is
    /// not the events shape's.
    #[test]
    fn postgis_map_section_validated_at_load() {
        let load = |toml: &str| {
            let tmp = TempDir::new().unwrap();
            let path = write_config(tmp.path(), "config.toml", toml);
            ServerConfig::from_file(path.to_str().unwrap()).map(|(config, _)| config)
        };
        let station = |map: &str| {
            format!(
                "{}\n[collections.postgis.map]\n{map}\n",
                nexus_postgis_toml().replace(
                    "apis = [\"edr\", \"features\"]",
                    "apis = [\"edr\", \"wms\"]",
                )
            )
        };
        assert!(load(&station(
            "max_age = \"P7D\"\nmarker_size = 64\ntime_step = \"PT6H\""
        ))
        .is_ok());
        assert!(load(&station("time_step = \"PT1M\"")).is_ok());
        for (map, expected) in [
            (
                "max_age = \"soon\"",
                "max_age 'soon' is not a valid ISO 8601 duration",
            ),
            ("max_age = \"P8D\"", "must be positive and at most P7D"),
            (
                "max_age = \"PT0S\"",
                "max_age 'PT0S' is not a valid ISO 8601 duration",
            ),
            ("marker_size = 0", "marker_size 0 is outside 1..=64"),
            ("marker_size = 65", "marker_size 65 is outside 1..=64"),
            (
                "time_step = \"PT30S\"",
                "time_step 'PT30S' must be whole seconds from PT1M to PT6H",
            ),
            (
                "time_step = \"PT7H\"",
                "time_step 'PT7H' must be whole seconds from PT1M to PT6H",
            ),
            (
                "time_step = \"often\"",
                "time_step 'often' is not a valid ISO 8601 duration",
            ),
        ] {
            let err = load(&station(map)).unwrap_err().to_string();
            assert!(err.contains(expected), "{map}: {err}");
        }
        // A misspelt key is an error, not a silently ignored setting.
        assert!(load(&station("maxage = \"PT1H\"")).is_err());

        // No map API reads it.
        let toml = format!(
            "{}\n[collections.postgis.map]\nmax_age = \"PT1H\"\n",
            nexus_postgis_toml()
        );
        let err = load(&toml).unwrap_err().to_string();
        assert!(err.contains("[postgis.map] needs a map API"), "{err}");

        // The events shape's strike layer has fixed settings.
        let toml = format!(
            "{}\n[collections.postgis.map]\nmax_age = \"PT1H\"\n",
            lightning_events_toml().replace("apis = [\"edr\"]", "apis = [\"edr\", \"wms\"]")
        );
        let err = load(&toml).unwrap_err().to_string();
        assert!(
            err.contains("[postgis.map] is not valid for observations.shape 'events'"),
            "{err}"
        );
    }

    /// #1204: `[bufr.map]` and `[csv.map]` are `[postgis.map]`'s shape with
    /// its checks, each message naming its own section. A section needs a
    /// map API, `[csv]` belongs to a CSV collection, and a misspelt key is an
    /// error. CSV collections without `[csv]` parse as before.
    #[test]
    fn bufr_and_csv_map_sections_validated_at_load() {
        let full = StationMapConfig {
            max_age: Some("PT30M".into()),
            marker_size: Some(8),
            draw_missing: Some(true),
            time_step: Some("PT5M".into()),
        };
        let full_toml =
            "max_age = \"PT30M\"\nmarker_size = 8\ndraw_missing = true\ntime_step = \"PT5M\"";
        // CSV: `engine_type` omitted is csv.
        let csv = |apis: &str, map: &str| {
            collection_with(&format!(
                "data_path = \"w.csv\"\napis = {apis}\n[collections.csv.map]\n{map}\n"
            ))
        };
        let ok = csv("[\"edr\", \"wms\"]", full_toml);
        assert!(ok.validate().is_ok(), "{:?}", ok.validate());
        assert_eq!(
            ok.collections[0].csv,
            Some(CsvConfig {
                map: Some(full.clone())
            })
        );
        let plain = collection_with("data_path = \"w.csv\"\napis = [\"edr\", \"features\"]\n");
        assert!(plain.validate().is_ok(), "{:?}", plain.validate());
        assert_eq!(plain.collections[0].csv, None);
        for (apis, map, expected) in [
            (
                "[\"tiles\"]",
                "marker_size = 0",
                "[csv.map].marker_size 0 is outside 1..=64",
            ),
            (
                "[\"maps\"]",
                "max_age = \"P8D\"",
                "[csv.map].max_age 'P8D' must be positive and at most P7D",
            ),
            (
                "[\"edr\", \"features\"]",
                "max_age = \"PT1H\"",
                "[csv.map] needs a map API in apis (wms, maps or tiles)",
            ),
        ] {
            let err = csv(apis, map).validate().unwrap_err().to_string();
            assert!(err.contains(expected), "{map}: {err}");
        }
        let err = collection_with(
            "engine_type = \"bufr\"\napis = [\"edr\"]\n[collections.bufr]\ndata_path = \"x\"\n\
             [collections.csv]\n",
        )
        .validate()
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("[collections.csv] is set but engine_type is 'bufr'"),
            "{err}"
        );
        assert!(toml::from_str::<CsvConfig>("mapp = 1").is_err());
        assert!(toml::from_str::<CsvConfig>("[map]\nmaxage = \"PT1H\"").is_err());

        // BUFR.
        let bufr = |apis: &str, map: &str| {
            collection_with(&format!(
                "engine_type = \"bufr\"\napis = {apis}\n[collections.bufr]\ndata_path = \"x\"\n\
                 [collections.bufr.map]\n{map}\n"
            ))
        };
        let ok = bufr("[\"edr\", \"tiles\"]", full_toml);
        assert!(ok.validate().is_ok(), "{:?}", ok.validate());
        assert_eq!(ok.collections[0].bufr.as_ref().unwrap().map, Some(full));
        for (apis, map, expected) in [
            (
                "[\"wms\"]",
                "time_step = \"PT30S\"",
                "[bufr.map].time_step 'PT30S' must be whole seconds from PT1M to PT6H",
            ),
            (
                "[\"wms\"]",
                "max_age = \"soon\"",
                "[bufr.map].max_age 'soon' is not a valid ISO 8601 duration",
            ),
            (
                "[\"edr\", \"features\"]",
                "marker_size = 4",
                "[bufr.map] needs a map API in apis (wms, maps or tiles)",
            ),
        ] {
            let err = bufr(apis, map).validate().unwrap_err().to_string();
            assert!(err.contains(expected), "{map}: {err}");
        }
        assert!(toml::from_str::<BufrConfig>("data_path = \"x\"\n[map]\nsize = 4\n").is_err());
        assert_eq!(
            toml::from_str::<BufrConfig>("data_path = \"x\"\n")
                .unwrap()
                .map,
            None
        );
    }

    #[test]
    fn postgis_events_requires_extent_bbox() {
        let tmp = TempDir::new().unwrap();
        let toml = lightning_events_toml().replace("extent_bbox = [4.0, 54.0, 42.0, 72.0]\n", "");
        let path = write_config(tmp.path(), "config.toml", &toml);
        let err = ServerConfig::from_file(path.to_str().unwrap())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("requires observations.extent_bbox"),
            "got: {err}"
        );
    }

    #[test]
    fn postgis_events_rejects_bad_time_col_tz() {
        let tmp = TempDir::new().unwrap();
        let toml =
            lightning_events_toml().replace("time_col_tz = \"UTC\"", "time_col_tz = \"Bad TZ!!\"");
        let path = write_config(tmp.path(), "config.toml", &toml);
        let err = ServerConfig::from_file(path.to_str().unwrap())
            .unwrap_err()
            .to_string();
        assert!(err.contains("not a valid IANA-like name"), "got: {err}");
    }

    #[test]
    fn postgis_events_rejects_locations_window() {
        let tmp = TempDir::new().unwrap();
        let toml = lightning_events_toml().replace(
            "default_datetime = \"PT1H\"",
            "default_datetime = \"PT1H\"\nlocations_window = \"PT24H\"",
        );
        let path = write_config(tmp.path(), "config.toml", &toml);
        let err = ServerConfig::from_file(path.to_str().unwrap())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("locations_window is not valid for shape 'events'"),
            "got: {err}"
        );
    }

    #[test]
    fn postgis_engine_requires_postgis_section() {
        let tmp = TempDir::new().unwrap();
        let toml = r#"
[server]
host = "127.0.0.1"
port = 8000

[[collections]]
id = "nexus-obs"
title = "Nexus"
description = "Nexus"
engine_type = "postgis"
"#;
        let path = write_config(tmp.path(), "config.toml", toml);
        let err = ServerConfig::from_file(path.to_str().unwrap())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("requires a [collections.postgis]"),
            "got: {err}"
        );
    }

    #[test]
    fn postgis_stations_optional_with_obs_geom_ok() {
        // Mode A: no [postgis.stations] block, but the per_parameter tables
        // carry a shared `geom_col` — locations are derived from observations.
        let tmp = TempDir::new().unwrap();
        let toml = r#"
[server]
host = "127.0.0.1"
port = 8000

[[collections]]
id = "obs"
title = "Obs"
description = "Obs"
engine_type = "postgis"
apis = ["edr", "features"]

[collections.postgis]
dsn_env = "OBS_DSN"

[collections.postgis.observations]
shape = "per_parameter"
station_fk_col = "wigos_id"
time_col = "time"
time_col_tz = "UTC"
value_col = "value"
geom_col = "the_geom"

[[collections.postgis.observations.tables]]
parameter = "t2m"
table = "public.airtemperature"

[[collections.postgis.parameters]]
name = "t2m"
label = "2 m air temperature"
unit = "degC"
"#;
        let path = write_config(tmp.path(), "config.toml", toml);
        let (config, _) = ServerConfig::from_file(path.to_str().unwrap()).unwrap();
        let pg = config.collections[0].postgis.as_ref().unwrap();
        assert!(pg.stations.is_none());
        assert!(pg.observations.obs_geom_available());
    }

    #[test]
    fn postgis_no_stations_no_geom_rejected() {
        // No stations table AND no observations geometry → cannot place any
        // location → hard config error.
        let tmp = TempDir::new().unwrap();
        let toml = r#"
[server]
host = "127.0.0.1"
port = 8000

[[collections]]
id = "obs"
title = "Obs"
description = "Obs"
engine_type = "postgis"

[collections.postgis]
dsn_env = "OBS_DSN"

[collections.postgis.observations]
shape = "long"
table = "public.obs"
station_fk_col = "station_id"
time_col = "time"
param_col = "param"
value_col = "value"

[[collections.postgis.parameters]]
name = "t2m"
label = "T"
unit = "degC"
"#;
        let path = write_config(tmp.path(), "config.toml", toml);
        let err = ServerConfig::from_file(path.to_str().unwrap())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("no [postgis.stations]") && err.contains("observations geometry"),
            "got: {err}"
        );
    }

    #[test]
    fn postgis_invalid_locations_window_rejected() {
        // A bad observations.locations_window must fail at config load, not at
        // the first metadata refresh. ("all" and valid ISO 8601 durations pass.)
        let tmp = TempDir::new().unwrap();
        let toml = r#"
[server]
host = "127.0.0.1"
port = 8000

[[collections]]
id = "obs"
title = "Obs"
description = "Obs"
engine_type = "postgis"

[collections.postgis]
dsn_env = "OBS_DSN"

[collections.postgis.observations]
shape = "per_parameter"
station_fk_col = "wigos_id"
time_col = "time"
time_col_tz = "UTC"
value_col = "value"
geom_col = "the_geom"
locations_window = "lol-not-a-duration"

[[collections.postgis.observations.tables]]
parameter = "t2m"
table = "public.airtemperature"

[[collections.postgis.parameters]]
name = "t2m"
label = "T"
unit = "degC"
"#;
        let path = write_config(tmp.path(), "config.toml", toml);
        let err = ServerConfig::from_file(path.to_str().unwrap())
            .unwrap_err()
            .to_string();
        assert!(err.contains("locations_window"), "got: {err}");
    }

    #[test]
    fn postgis_requires_at_least_one_parameter() {
        let tmp = TempDir::new().unwrap();
        let toml = r#"
[server]
host = "127.0.0.1"
port = 8000

[[collections]]
id = "obs"
title = "Obs"
description = "Obs"
engine_type = "postgis"

[collections.postgis]
dsn_env = "OBS_DSN"

[collections.postgis.stations]
table = "public.stations"
id_col = "id"
label_col = "name"
geom_col = "geom"

[collections.postgis.observations]
shape = "long"
table = "public.obs"
station_fk_col = "station_id"
time_col = "time"
param_col = "param"
value_col = "value"
"#;
        let path = write_config(tmp.path(), "config.toml", toml);
        let err = ServerConfig::from_file(path.to_str().unwrap())
            .unwrap_err()
            .to_string();
        assert!(err.contains("at least one [[parameters]]"), "got: {err}");
    }

    /// The whole config's `Debug` output has no admin token, broker password
    /// or literal DSN (#1609); what is no secret is still there.
    #[test]
    fn debug_output_has_no_secrets() {
        let config: ServerConfig = toml::from_str(
            r#"
[server]
host = "127.0.0.1"
port = 8000
base_url = "https://user:hunter2@api.example.com"
admin_token = "hunter2"

[[collections]]
id = "alerts"
title = "t"
description = "d"
engine_type = "cap"
[collections.cap.wis2]
broker = "mqtts://user:hunter2@broker.example"
password = "hunter2"
topics = ["cache/a"]

[[collections]]
id = "obs"
title = "t"
description = "d"
engine_type = "postgis"
[collections.postgis]
dsn_env = "postgres://user:hunter2@db.example/obs"
[collections.postgis.observations]
shape = "long"
table = "public.obs"
time_col = "time"
"#,
        )
        .unwrap();
        for shown in [format!("{config:?}"), format!("{config:#?}")] {
            assert!(!shown.contains("hunter2"), "{shown}");
            for kept in [
                "admin_token: Some(",
                "https://api.example.com",
                "mqtts://broker.example",
                "public.obs",
            ] {
                assert!(shown.contains(kept), "{kept}: {shown}");
            }
        }

        let mut postgis = config.collections[1].postgis.clone().unwrap();
        postgis.dsn_env = "OBS_DSN".into();
        assert!(format!("{postgis:?}").contains("dsn_env: \"OBS_DSN\""));
        let public = format!("{:?}", Wis2Config::default());
        assert!(public.contains("password: \"everyone\""), "{public}");
        let unset = format!("{:?}", ServerConfig::default_for_auto());
        assert!(unset.contains("admin_token: None"), "{unset}");
    }

    /// A file that does not parse is named with the line and key at fault,
    /// never with the line itself, which can hold a secret (#1609).
    #[test]
    fn a_parse_error_names_file_line_and_key_without_the_value() {
        let tmp = TempDir::new().unwrap();
        let main = "[server]\nhost = \"127.0.0.1\"\nport = 8000\n";
        let load = |toml: &str| {
            let path = write_config(tmp.path(), "config.toml", toml);
            let error = ServerConfig::from_file(path.to_str().unwrap()).unwrap_err();
            error.to_string()
        };
        let error = load(&format!("{main}admin_token = s3cret\n"));
        assert!(error.contains("config.toml: line 4, column "), "{error}");
        assert!(error.contains("`admin_token` in [server]"), "{error}");
        assert!(!error.contains("s3cret"), "{error}");

        let dir = tmp.path().join("collections.d");
        std::fs::create_dir(&dir).unwrap();
        let main = format!("{main}collections_dir = \"collections.d\"\n");
        let head = "id = \"a\"\ntitle = \"t\"\ndescription = \"d\"\n";
        for (rest, place) in [
            (
                "data_path = \"https://u:s3cret@h.example/x?sig=s3cret",
                "`data_path`",
            ),
            (
                "[grib]\nmax_runs = \"https://u:s3cret@h.example/x?sig=s3cret\"",
                "line 5, column 12, `max_runs` in [grib]: invalid type",
            ),
            (
                "[cap.wis2]\npassword = [\"s3cret\"]",
                "`password` in [cap.wis2]: invalid type",
            ),
        ] {
            write_config(&dir, "a.toml", &format!("{head}{rest}\n"));
            let error = load(&main);
            assert!(error.contains("a.toml: line "), "{error}");
            assert!(error.contains(place), "{error}");
            assert!(!error.contains("s3cret"), "{error}");
        }
    }

    /// `token_env` and `password_env` holding the secret itself are refused
    /// without echoing it.
    #[test]
    fn a_secret_in_place_of_a_variable_name_is_not_in_the_error() {
        let wis2 = Wis2Config {
            password_env: Some("s3cret-token".into()),
            topics: vec!["cache/a".into()],
            ..Wis2Config::default()
        };
        let error = validate_wis2("a", "cap.wis2", &wis2)
            .unwrap_err()
            .to_string();
        assert!(error.contains("password_env"), "{error}");
        assert!(!error.contains("s3cret"), "{error}");
        let config: ServerConfig = toml::from_str(
            "[server]\nhost = \"h\"\nport = 1\n[mcp]\nenabled = true\ntoken_env = \"s3cret-token\"\n",
        )
        .unwrap();
        let error = config.validate().unwrap_err().to_string();
        assert!(error.contains("token_env"), "{error}");
        assert!(!error.contains("s3cret"), "{error}");
    }

    /// A `dsn_env` holding a connection string is refused without echoing it.
    #[test]
    fn a_rejected_dsn_env_is_not_in_the_error() {
        let config: PostgisConfig = toml::from_str(
            "dsn_env = \"host=db password=hunter2\"\n\
             [observations]\nshape = \"long\"\ntable = \"obs\"\ntime_col = \"time\"\n",
        )
        .unwrap();
        let error = validate_postgis("obs", &config).unwrap_err().to_string();
        assert!(
            error.contains("dsn_env is not a valid env var name"),
            "{error}"
        );
        assert!(!error.contains("hunter2"), "{error}");
    }

    /// An inline admin token and `trust_proxy_headers = true` load, each with
    /// a warning that never holds the token (#1609).
    #[test]
    fn weak_server_settings_are_warned_about() {
        let tmp = TempDir::new().unwrap();
        let warnings = |settings: &str| {
            let toml = format!("[server]\nhost = \"127.0.0.1\"\nport = 8000\n{settings}");
            let path = write_config(tmp.path(), "config.toml", &toml);
            ServerConfig::from_file(path.to_str().unwrap()).unwrap().1
        };
        let token = warnings("admin_token = \"hunter2\"");
        assert_eq!(token.len(), 1, "{token:?}");
        assert!(token[0].contains("ADMIN_TOKEN environment variable"));
        assert!(!token[0].contains("hunter2"));
        let proxy = warnings("trust_proxy_headers = true");
        assert_eq!(proxy.len(), 1, "{proxy:?}");
        assert!(proxy[0].contains("deprecated") && proxy[0].contains("\"x-forwarded\""));
        for fine in [
            "",
            "admin_token = \" \"",
            "trust_proxy_headers = false",
            "trust_proxy_headers = \"x-forwarded\"",
            "trust_proxy_headers = \"forwarded\"",
        ] {
            assert_eq!(warnings(fine), Vec::<String>::new(), "{fine}");
        }
    }

    /// Combines both MC_ALLOW_INLINE_DB_URL paths (reject without opt-in,
    /// accept with it) into one test — cargo test runs tests in parallel and
    /// the process-wide env var can't be split across two test fns safely.
    #[test]
    fn postgis_literal_dsn_opt_in_behavior() {
        let tmp = TempDir::new().unwrap();
        let toml = r#"
[server]
host = "127.0.0.1"
port = 8000

[[collections]]
id = "obs"
title = "Obs"
description = "Obs"
engine_type = "postgis"

[collections.postgis]
dsn_env = "postgres://user:pass@localhost/obs"

[collections.postgis.stations]
table = "public.stations"
id_col = "id"
label_col = "name"
geom_col = "geom"

[collections.postgis.observations]
shape = "long"
table = "public.obs"
station_fk_col = "station_id"
time_col = "time"
param_col = "param"
value_col = "value"

[[collections.postgis.parameters]]
name = "t2m"
label = "Temp"
unit = "C"
"#;
        let path = write_config(tmp.path(), "config.toml", toml);

        // SAFETY: mutating process-wide env is racy across threads, but we
        // hold the guard across both calls before restoring.
        let guard = inline_db_url_guard();
        guard.set(None);
        let err = ServerConfig::from_file(path.to_str().unwrap())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("literal database URL") || err.contains("MC_ALLOW_INLINE_DB_URL"),
            "without opt-in, expected rejection: {err}"
        );

        guard.set(Some("1"));
        let result = ServerConfig::from_file(path.to_str().unwrap());
        assert!(
            result.is_ok(),
            "with opt-in, expected accept: {:?}",
            result.err()
        );
    }

    // Tiny hand-rolled guard that serializes MC_ALLOW_INLINE_DB_URL mutations
    // without adding serial_test as a dep. Tests that touch this env var
    // MUST go through this guard — the lock is held for the test's duration.
    struct InlineDbUrlGuard<'a> {
        // Held for the duration of the guard; releases the mutex on Drop.
        #[allow(dead_code)]
        lock: std::sync::MutexGuard<'a, ()>,
    }
    impl InlineDbUrlGuard<'_> {
        fn set(&self, value: Option<&str>) {
            // SAFETY: lock is held for the duration of this guard.
            unsafe {
                match value {
                    Some(v) => std::env::set_var("MC_ALLOW_INLINE_DB_URL", v),
                    None => std::env::remove_var("MC_ALLOW_INLINE_DB_URL"),
                }
            }
        }
    }
    impl Drop for InlineDbUrlGuard<'_> {
        fn drop(&mut self) {
            // SAFETY: lock is held for the duration of this guard.
            unsafe {
                std::env::remove_var("MC_ALLOW_INLINE_DB_URL");
            }
        }
    }
    fn inline_db_url_guard() -> InlineDbUrlGuard<'static> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        InlineDbUrlGuard {
            lock: LOCK.lock().unwrap_or_else(|p| p.into_inner()),
        }
    }

    #[test]
    fn postgis_rejects_malicious_identifier() {
        let tmp = TempDir::new().unwrap();
        let toml = r#"
[server]
host = "127.0.0.1"
port = 8000

[[collections]]
id = "obs"
title = "Obs"
description = "Obs"
engine_type = "postgis"

[collections.postgis]
dsn_env = "OBS_DSN"

[collections.postgis.stations]
table = "public.stations"
id_col = "\"; DROP TABLE x;--"
label_col = "name"
geom_col = "geom"

[collections.postgis.observations]
shape = "long"
table = "public.obs"
station_fk_col = "station_id"
time_col = "time"
param_col = "param"
value_col = "value"

[[collections.postgis.parameters]]
name = "t2m"
label = "Temp"
unit = "C"
"#;
        let path = write_config(tmp.path(), "config.toml", toml);
        let err = ServerConfig::from_file(path.to_str().unwrap())
            .unwrap_err()
            .to_string();
        assert!(err.contains("is not a valid SQL identifier"), "got: {err}");
    }

    #[test]
    fn postgis_wide_with_param_col_rejected() {
        let tmp = TempDir::new().unwrap();
        let toml = r#"
[server]
host = "127.0.0.1"
port = 8000

[[collections]]
id = "obs"
title = "Obs"
description = "Obs"
engine_type = "postgis"

[collections.postgis]
dsn_env = "OBS_DSN"

[collections.postgis.stations]
table = "public.stations"
id_col = "id"
label_col = "name"
geom_col = "geom"

[collections.postgis.observations]
shape = "wide"
table = "public.obs"
station_fk_col = "station_id"
time_col = "time"
param_col = "param"

[[collections.postgis.observations.columns]]
parameter = "t2m"
column = "temperature"

[[collections.postgis.parameters]]
name = "t2m"
label = "Temp"
unit = "C"
"#;
        let path = write_config(tmp.path(), "config.toml", toml);
        let err = ServerConfig::from_file(path.to_str().unwrap())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("'wide' does not allow observations.param_col"),
            "got: {err}"
        );
    }

    #[test]
    fn postgis_long_with_columns_rejected() {
        let tmp = TempDir::new().unwrap();
        let toml = r#"
[server]
host = "127.0.0.1"
port = 8000

[[collections]]
id = "obs"
title = "Obs"
description = "Obs"
engine_type = "postgis"

[collections.postgis]
dsn_env = "OBS_DSN"

[collections.postgis.stations]
table = "public.stations"
id_col = "id"
label_col = "name"
geom_col = "geom"

[collections.postgis.observations]
shape = "long"
table = "public.obs"
station_fk_col = "station_id"
time_col = "time"
param_col = "param"
value_col = "value"

[[collections.postgis.observations.columns]]
parameter = "t2m"
column = "temperature"

[[collections.postgis.parameters]]
name = "t2m"
label = "Temp"
unit = "C"
"#;
        let path = write_config(tmp.path(), "config.toml", toml);
        let err = ServerConfig::from_file(path.to_str().unwrap())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("'long' does not allow [[observations.columns]]"),
            "got: {err}"
        );
    }

    #[test]
    fn postgis_per_parameter_with_table_field_rejected() {
        let tmp = TempDir::new().unwrap();
        let toml = r#"
[server]
host = "127.0.0.1"
port = 8000

[[collections]]
id = "obs"
title = "Obs"
description = "Obs"
engine_type = "postgis"

[collections.postgis]
dsn_env = "OBS_DSN"

[collections.postgis.stations]
table = "public.stations"
id_col = "id"
label_col = "name"
geom_col = "geom"

[collections.postgis.observations]
shape = "per_parameter"
table = "public.obs"
station_fk_col = "station_id"
time_col = "time"
value_col = "value"

[[collections.postgis.observations.tables]]
parameter = "t2m"
table = "public.temp"

[[collections.postgis.parameters]]
name = "t2m"
label = "Temp"
unit = "C"
"#;
        let path = write_config(tmp.path(), "config.toml", toml);
        let err = ServerConfig::from_file(path.to_str().unwrap())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("'per_parameter' does not allow observations.table"),
            "got: {err}"
        );
    }

    #[test]
    fn postgis_unknown_shape_rejected() {
        let tmp = TempDir::new().unwrap();
        let toml = r#"
[server]
host = "127.0.0.1"
port = 8000

[[collections]]
id = "obs"
title = "Obs"
description = "Obs"
engine_type = "postgis"

[collections.postgis]
dsn_env = "OBS_DSN"

[collections.postgis.stations]
table = "public.stations"
id_col = "id"
label_col = "name"
geom_col = "geom"

[collections.postgis.observations]
shape = "bogus"

[[collections.postgis.parameters]]
name = "t2m"
label = "Temp"
unit = "C"
"#;
        let path = write_config(tmp.path(), "config.toml", toml);
        let err = ServerConfig::from_file(path.to_str().unwrap())
            .unwrap_err()
            .to_string();
        assert!(err.contains("'bogus'"), "got: {err}");
    }

    #[test]
    fn postgis_parameter_not_mapped_in_columns_rejected() {
        let tmp = TempDir::new().unwrap();
        let toml = r#"
[server]
host = "127.0.0.1"
port = 8000

[[collections]]
id = "obs"
title = "Obs"
description = "Obs"
engine_type = "postgis"

[collections.postgis]
dsn_env = "OBS_DSN"

[collections.postgis.stations]
table = "public.stations"
id_col = "id"
label_col = "name"
geom_col = "geom"

[collections.postgis.observations]
shape = "wide"
table = "public.obs"
station_fk_col = "station_id"
time_col = "time"

[[collections.postgis.observations.columns]]
parameter = "t2m"
column = "temperature"

[[collections.postgis.parameters]]
name = "ws_10m"
label = "Wind"
unit = "m/s"
"#;
        let path = write_config(tmp.path(), "config.toml", toml);
        let err = ServerConfig::from_file(path.to_str().unwrap())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("'ws_10m'") && err.contains("not mapped"),
            "got: {err}"
        );
    }

    #[test]
    fn postgis_section_without_postgis_engine_rejected() {
        let tmp = TempDir::new().unwrap();
        let toml = r#"
[server]
host = "127.0.0.1"
port = 8000

[[collections]]
id = "obs"
title = "Obs"
description = "Obs"

[collections.postgis]
dsn_env = "OBS_DSN"

[collections.postgis.stations]
table = "public.stations"
id_col = "id"
label_col = "name"
geom_col = "geom"

[collections.postgis.observations]
shape = "long"
table = "public.obs"
station_fk_col = "station_id"
time_col = "time"
param_col = "param"
value_col = "value"

[[collections.postgis.parameters]]
name = "t2m"
label = "Temp"
unit = "C"
"#;
        let path = write_config(tmp.path(), "config.toml", toml);
        let err = ServerConfig::from_file(path.to_str().unwrap())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("[collections.postgis] is set but engine_type"),
            "got: {err}"
        );
    }

    #[test]
    fn is_valid_sql_identifier_cases() {
        // accepts
        assert!(is_valid_sql_identifier("_"));
        assert!(is_valid_sql_identifier("a"));
        assert!(is_valid_sql_identifier("a1"));
        assert!(is_valid_sql_identifier("wigos_id"));
        assert!(is_valid_sql_identifier(&"a".repeat(63)));

        // rejects
        assert!(!is_valid_sql_identifier(""));
        assert!(!is_valid_sql_identifier(&"a".repeat(64)));
        assert!(!is_valid_sql_identifier("1abc"));
        assert!(!is_valid_sql_identifier("a\"b"));
        assert!(!is_valid_sql_identifier("a\0b"));
        assert!(!is_valid_sql_identifier("\"; DROP TABLE x;--"));
        assert!(!is_valid_sql_identifier("a b"));
        assert!(!is_valid_sql_identifier("a-b"));
    }

    #[test]
    fn validate_stations_where_clause_accepts_simple_filters() {
        for ok in [
            "active = true",
            "quality_code IN (1, 2, 3)",
            "country_code = 'FI'",
            "obs_count > 0 AND station_type != 'mobile'",
        ] {
            validate_stations_where_clause("c", ok)
                .unwrap_or_else(|e| panic!("expected OK for '{ok}', got {e:?}"));
        }
    }

    #[test]
    fn validate_stations_where_clause_rejects_injection() {
        // Each of these should surface as a config error so a typo or
        // compromised config file cannot chain a destructive statement.
        for bad in [
            "1=1; DROP TABLE stations;--",
            "1=1; DELETE FROM stations",
            "1=1 -- and more",
            "1=1 /* comment */",
            "status = 'ok' */",
            "DROP TABLE stations",
            "x = 1 OR DELETE x",
            "TRUNCATE stations",
            "grant select to public",
            "1; copy stations to program 'evil'",
            // Data-exfil / dynamic-execution — flagged in PR review.
            "territory = 'x' UNION SELECT password FROM admin_users",
            "1=1 EXECUTE 'DROP TABLE stations'",
            "1=1 call do_something()",
            "1=1 perform evil()",
            // Correlated subquery — needs SELECT/FROM in the blocklist.
            "territory = (SELECT territory FROM stations LIMIT 1)",
            // Whitespace bypass — verbs separated by non-space whitespace.
            "active\nunion\nselect 1",
            "active\tdelete\tfrom stations",
        ] {
            assert!(
                validate_stations_where_clause("c", bad).is_err(),
                "expected error for '{bad}'"
            );
        }
    }

    #[test]
    fn validate_stations_where_clause_rejects_oversize() {
        let long = "a = ".to_string() + &"1".repeat(520);
        assert!(validate_stations_where_clause("c", &long).is_err());
    }

    #[test]
    fn validate_qualified_table_cases() {
        assert_eq!(
            validate_qualified_table("stations"),
            Ok(("public", "stations"))
        );
        assert_eq!(
            validate_qualified_table("weather.stations"),
            Ok(("weather", "stations"))
        );
        assert!(validate_qualified_table("a.b.c").is_err());
        assert!(validate_qualified_table(".bare").is_err());
        assert!(validate_qualified_table("bare.").is_err());
        assert!(validate_qualified_table("1schema.tbl").is_err());
    }

    /// A GMGSI product names its mosaic and takes no band.
    #[test]
    fn validate_satellite_gmgsi_products() {
        let config = |product: &str, band: Option<u8>| SatelliteConfig {
            provider: "gmgsi".into(),
            data_path: Some("testdata/gmgsi".into()),
            endpoint: None,
            bucket: None,
            time_window: None,
            poll_interval_secs: 60,
            products: vec![SatelliteProductConfig {
                parameter: "ir_longwave".into(),
                title: "Longwave IR display counts".into(),
                unit: "1".into(),
                product: product.into(),
                band,
                variable: "data".into(),
            }],
            composites: Vec::new(),
        };
        for product in GMGSI_PRODUCTS {
            assert!(validate_satellite("g", &config(product, None)).is_ok());
        }
        let err = |product: &str, band| {
            validate_satellite("g", &config(product, band))
                .unwrap_err()
                .to_string()
        };
        assert!(err("LW", Some(13)).contains("takes no 'band'"));
        assert!(err("SSR", None).contains("not one of LW, SW, WV, VIS"));
        assert!(err("ABI-L2-CMIPF", None).contains("not one of"));
        let mut other = config("LW", None);
        other.provider = "gk".into();
        assert!(validate_satellite("g", &other)
            .unwrap_err()
            .to_string()
            .contains("gmgsi"));
    }

    /// A GK2A product names the full disk and a calibrated band; any other
    /// band is refused at load, naming why.
    #[test]
    fn validate_satellite_gk2a_products() {
        let config = |product: &str, band: Option<u8>| SatelliteConfig {
            provider: "gk2a".into(),
            data_path: Some("testdata/gk2a-ami".into()),
            endpoint: None,
            bucket: None,
            time_window: None,
            poll_interval_secs: 60,
            composites: Vec::new(),
            products: vec![SatelliteProductConfig {
                parameter: "ir_10_5".into(),
                title: "IR 10.5 µm brightness temperature".into(),
                unit: "K".into(),
                product: product.into(),
                band,
                variable: "image_pixel_values".into(),
            }],
        };
        assert!(validate_satellite("g", &config("FD", Some(13))).is_ok());
        let err = |product: &str, band| {
            validate_satellite("g", &config(product, band))
                .unwrap_err()
                .to_string()
        };
        assert!(err("FD", Some(14)).contains("only band 13 (IR105)"));
        assert!(err("FD", Some(7)).contains("central wavenumber"));
        assert!(err("FD", None).contains("needs a 'band'"));
        assert!(err("LA", Some(13)).contains("not one of FD"));
        let mut other = config("FD", Some(13));
        other.provider = "gk2b".into();
        assert!(validate_satellite("g", &other)
            .unwrap_err()
            .to_string()
            .contains("gk2a"));
    }
}

#[cfg(test)]
mod satellite_composite_tests {
    use super::{validate_satellite, SatelliteConfig};

    /// A local-directory collection with IR and water-vapour products, plus
    /// the `[[composites]]` given in TOML.
    fn config(composites: &str) -> Result<SatelliteConfig, toml::de::Error> {
        toml::from_str(&format!(
            r#"
            data_path = "/data/goes"

            [[products]]
            parameter = "ir_10_3"
            title = "IR"
            unit = "K"
            product = "ABI-L2-CMIPF"
            band = 13
            variable = "CMI"

            [[products]]
            parameter = "wv_6_2"
            title = "WV"
            unit = "K"
            product = "ABI-L2-CMIPF"
            band = 8
            variable = "CMI"

            {composites}
            "#
        ))
    }

    fn error(composites: &str) -> String {
        let cfg = config(composites).expect("parses");
        validate_satellite("goes", &cfg)
            .expect_err("invalid")
            .to_string()
    }

    const VALID: &str = r#"
        [[composites]]
        name = "wv_ir"
        title = "Water vapour and IR"
        red = { parameter = "wv_6_2", minus = "ir_10_3", min = -40, max = 5.0 }
        green = { parameter = "ir_10_3", min = 180.0, max = 330.0, gamma = 2.0 }

        [composites.blue]
        parameter = "wv_6_2"
        min = 243.0
        max = 208.0
    "#;

    #[test]
    fn explicit_channels_parse_and_validate() {
        let cfg = config(VALID).unwrap();
        validate_satellite("goes", &cfg).unwrap();
        let composite = &cfg.composites[0];
        assert_eq!(composite.name, "wv_ir");
        assert_eq!(composite.title.as_deref(), Some("Water vapour and IR"));
        let red = composite.red.as_ref().unwrap();
        assert_eq!(red.minus.as_deref(), Some("ir_10_3"));
        // An integer range reads as a float; gamma defaults to linear.
        assert_eq!((red.min, red.max, red.gamma), (-40.0, 5.0, 1.0));
        assert_eq!(composite.green.as_ref().unwrap().gamma, 2.0);
        let blue = composite.blue.as_ref().unwrap();
        assert_eq!(
            (blue.min, blue.max, blue.minus.as_deref()),
            (243.0, 208.0, None)
        );
        // No composites at all is the default.
        assert!(config("").unwrap().composites.is_empty());
    }

    #[test]
    fn invalid_composites_are_rejected() {
        let channels = r#"
            red = { parameter = "wv_6_2", min = 0.0, max = 1.0 }
            green = { parameter = "wv_6_2", min = 0.0, max = 1.0 }
            blue = { parameter = "wv_6_2", min = 0.0, max = 1.0 }
        "#;
        let composite = |head: &str| format!("[[composites]]\n{head}\n{channels}");
        for (composites, expected) in [
            (composite(r#"name = "Airmass""#), "must match ^[a-z0-9_]+$"),
            (composite(r#"name = """#), "must match ^[a-z0-9_]+$"),
            (
                format!(
                    "{}\n{}",
                    composite(r#"name = "rgb""#),
                    composite(r#"name = "rgb""#)
                ),
                "'rgb' is listed twice",
            ),
            (
                composite(r#"name = "ir_10_3""#),
                "has the name of a [[satellite.products]] parameter",
            ),
            (
                composite("name = \"rgb\"\ntitle = \"  \""),
                "has an empty 'title'",
            ),
        ] {
            let message = error(&composites);
            assert!(message.contains(expected), "{composites}: {message}");
        }

        let head = "[[composites]]\nname = \"rgb\"";
        let red = r#"red = { parameter = "wv_6_2", min = 0.0, max = 1.0 }"#;
        let green = r#"green = { parameter = "wv_6_2", min = 0.0, max = 1.0 }"#;
        for (blue, expected) in [
            ("", "needs a 'blue' channel"),
            (
                r#"blue = { parameter = "vis", min = 0.0, max = 1.0 }"#,
                "blue channel reads 'vis', which is not a [[satellite.products]] parameter",
            ),
            (
                r#"blue = { parameter = "wv_6_2", minus = "vis", min = 0.0, max = 1.0 }"#,
                "blue channel reads 'vis'",
            ),
            (
                r#"blue = { parameter = "wv_6_2", minus = "wv_6_2", min = 0.0, max = 1.0 }"#,
                "blue channel subtracts 'wv_6_2' from itself",
            ),
            (
                r#"blue = { parameter = "wv_6_2", min = 1.0, max = 1.0 }"#,
                "blue channel: min and max must be finite and differ, got 1 and 1",
            ),
            (
                r#"blue = { parameter = "wv_6_2", min = nan, max = 1.0 }"#,
                "min and max must be finite and differ",
            ),
            (
                r#"blue = { parameter = "wv_6_2", min = 0.0, max = inf }"#,
                "min and max must be finite and differ",
            ),
            (
                r#"blue = { parameter = "wv_6_2", min = 0.0, max = 1.0, gamma = 0.0 }"#,
                "blue channel: gamma must be finite and greater than 0, got 0",
            ),
            (
                r#"blue = { parameter = "wv_6_2", min = 0.0, max = 1.0, gamma = -1.0 }"#,
                "gamma must be finite and greater than 0",
            ),
            (
                r#"blue = { parameter = "wv_6_2", min = 0.0, max = 1.0, gamma = inf }"#,
                "gamma must be finite and greater than 0",
            ),
        ] {
            let message = error(&format!("{head}\n{red}\n{green}\n{blue}"));
            assert!(message.contains(expected), "{blue}: {message}");
            assert!(message.contains("Collection 'goes': satellite composite 'rgb'"));
        }
        assert!(error(&format!("{head}\n{green}")).contains("needs a 'red' channel"));
    }

    /// A collection of `provider` with one brightness-temperature product
    /// per `(parameter, band)`, plus the `[[composites]]` given in TOML.
    fn bands_config(provider: &str, bands: &[(&str, u8)], composites: &str) -> SatelliteConfig {
        let product = if provider == "isatss" {
            "HFD"
        } else {
            "ABI-L2-CMIPF"
        };
        let products: String = bands
            .iter()
            .map(|(parameter, band)| {
                format!(
                    "[[products]]\nparameter = \"{parameter}\"\ntitle = \"{parameter}\"\n\
                     unit = \"K\"\nproduct = \"{product}\"\nband = {band}\nvariable = \"CMI\"\n"
                )
            })
            .collect();
        toml::from_str(&format!(
            "provider = \"{provider}\"\ndata_path = \"/data/sat\"\n{products}\n{composites}"
        ))
        .expect("parses")
    }

    /// The ABI bands both recipes read, named by wavelength.
    const ABI: [(&str, u8); 6] = [
        ("ir_3_9", 7),
        ("wv_6_2", 8),
        ("wv_7_3", 10),
        ("ir_9_6", 12),
        ("ir_10_3", 13),
        ("ir_12_3", 15),
    ];

    /// The AHI bands both recipes read: satpy's AHI recipes add band 14.
    const AHI: [(&str, u8); 7] = [
        ("b07", 7),
        ("b08", 8),
        ("b10", 10),
        ("b12", 12),
        ("b13", 13),
        ("b14", 14),
        ("b15", 15),
    ];

    const RECIPES: &str = r#"
        [[composites]]
        name = "airmass"
        recipe = "airmass"

        [[composites]]
        name = "night"
        title = "Fog and low cloud"
        recipe = "night_microphysics"
    "#;

    /// A channel as `(parameter, minus, min, max, gamma)`.
    fn spec(channel: &crate::map_engine::CompositeChannel) -> (&str, Option<&str>, f64, f64, f64) {
        (
            channel.parameter.as_str(),
            channel.minus.as_deref(),
            channel.min,
            channel.max,
            channel.gamma,
        )
    }

    fn defs(cfg: &SatelliteConfig) -> Vec<crate::map_engine::CompositeDef> {
        validate_satellite("goes", cfg).expect("valid");
        cfg.composites
            .iter()
            .map(|c| super::satellite_composite_def("goes", cfg, c).unwrap())
            .collect()
    }

    /// A recipe fills the cited channels, each band read from the product
    /// with that `band`, and titles the layer unless the config does.
    #[test]
    fn recipes_fill_the_channels_from_the_products_bands() {
        let abi = defs(&bands_config("goes-r", &ABI, RECIPES));
        assert_eq!(abi[0].name, "airmass");
        assert_eq!(abi[0].title, "Airmass RGB");
        assert_eq!(
            abi[0].channels.each_ref().map(spec),
            [
                ("wv_6_2", Some("wv_7_3"), -26.2, 0.6, 1.0),
                ("ir_9_6", Some("ir_10_3"), -43.2, 6.7, 1.0),
                ("wv_6_2", None, 243.9, 208.5, 1.0),
            ]
        );
        assert_eq!(abi[1].name, "night");
        assert_eq!(abi[1].title, "Fog and low cloud", "a given title wins");
        assert_eq!(
            abi[1].channels.each_ref().map(spec),
            [
                ("ir_12_3", Some("ir_10_3"), -6.7, 2.6, 1.0),
                ("ir_10_3", Some("ir_3_9"), -3.1, 5.2, 1.0),
                ("ir_10_3", None, 243.55, 292.65, 1.0),
            ]
        );

        // Product order does not matter: bands are matched by number.
        let mut shuffled = ABI;
        shuffled.reverse();
        assert_eq!(defs(&bands_config("goes-r", &shuffled, RECIPES)), abi);

        // Himawari takes satpy's AHI recipes.
        let ahi = defs(&bands_config("isatss", &AHI, RECIPES));
        assert_eq!(
            ahi[0].channels.each_ref().map(spec),
            [
                ("b08", Some("b10"), -26.2, 0.6, 1.0),
                ("b12", Some("b14"), -43.2, 6.7, 1.0),
                ("b08", None, 243.9, 208.5, 1.0),
            ]
        );
        assert_eq!(
            ahi[1].channels.each_ref().map(spec),
            [
                ("b15", Some("b13"), -4.0, 2.0, 1.0),
                ("b14", Some("b07"), 0.0, 10.0, 1.0),
                ("b13", None, 243.0, 293.0, 1.0),
            ]
        );
        let untitled = "[[composites]]\nname = \"nm\"\nrecipe = \"night_microphysics\"";
        assert_eq!(
            defs(&bands_config("isatss", &AHI, untitled))[0].title,
            "Night Microphysics RGB"
        );
    }

    /// A recipe composite is the composite its channels spell out.
    #[test]
    fn a_recipe_equals_its_channels_written_out() {
        let written = r#"
            [[composites]]
            name = "airmass"
            title = "Airmass RGB"
            red = { parameter = "wv_6_2", minus = "wv_7_3", min = -26.2, max = 0.6 }
            green = { parameter = "ir_9_6", minus = "ir_10_3", min = -43.2, max = 6.7 }
            blue = { parameter = "wv_6_2", min = 243.9, max = 208.5 }
        "#;
        let recipe = "[[composites]]\nname = \"airmass\"\nrecipe = \"airmass\"";
        assert_eq!(
            defs(&bands_config("goes-r", &ABI, recipe)),
            defs(&bands_config("goes-r", &ABI, written))
        );
    }

    #[test]
    fn recipe_errors_name_the_fix() {
        let error = |provider: &str, bands: &[(&str, u8)], composites: &str| {
            validate_satellite("goes", &bands_config(provider, bands, composites))
                .expect_err("invalid")
                .to_string()
        };
        let head = "[[composites]]\nname = \"rgb\"";
        let red = r#"red = { parameter = "wv_6_2", min = 0.0, max = 1.0 }"#;
        let blue = r#"blue = { parameter = "wv_6_2", min = 0.0, max = 1.0 }"#;
        for (composites, expected) in [
            (
                format!("{head}\nrecipe = \"airmass\"\n{red}"),
                "recipe 'airmass' sets the red, green and blue channels itself; \
                 remove the red channel or the recipe",
            ),
            (
                format!("{head}\nrecipe = \"airmass\"\n{red}\n{blue}"),
                "remove the red and blue channels or the recipe",
            ),
            (
                format!("{head}\nrecipe = \"true_color\""),
                "unknown recipe 'true_color' (known: airmass, night_microphysics)",
            ),
        ] {
            let message = error("goes-r", &ABI, &composites);
            assert!(message.contains(expected), "{composites}: {message}");
            assert!(message.contains("Collection 'goes': satellite composite 'rgb'"));
        }

        // Missing bands are named with the recipe that reads them.
        let airmass = format!("{head}\nrecipe = \"airmass\"");
        let message = error("goes-r", &[("ir_10_3", 13), ("wv_6_2", 8)], &airmass);
        assert!(
            message.contains(
                "recipe 'airmass' reads ABI bands 8, 10, 12 and 13, and no \
                 [[satellite.products]] entry has 'band' = 10 or 12"
            ),
            "{message}"
        );
        let message = error("isatss", &ABI, &airmass);
        assert!(
            message.contains(
                "reads AHI bands 8, 10, 12 and 14, and no [[satellite.products]] entry \
                 has 'band' = 14"
            ),
            "{message}"
        );

        // A band two products have is ambiguous.
        let mut twice = ABI.to_vec();
        twice.push(("ir_10_3_copy", 13));
        let message = error("goes-r", &twice, &airmass);
        assert!(
            message.contains(
                "recipe 'airmass' reads ABI band 13, which products 'ir_10_3' and \
                 'ir_10_3_copy' each have"
            ),
            "{message}"
        );
    }

    /// Recipes read brightness temperatures: a band declared in another
    /// unit (an L1b radiance), or a provider without them, is refused. A
    /// band in kelvin spelled another way is kelvin.
    #[test]
    fn recipes_need_brightness_temperatures() {
        let recipe = "[[composites]]\nname = \"rgb\"\nrecipe = \"night_microphysics\"";
        for unit in ["kelvin", "degK", " K "] {
            let mut spelled = bands_config("goes-r", &ABI, recipe);
            spelled.products[0].unit = unit.into();
            validate_satellite("goes", &spelled).unwrap_or_else(|e| panic!("{unit:?}: {e}"));
        }
        let mut radiance = bands_config("goes-r", &ABI, recipe);
        radiance.products[0].unit = "mW m-2 sr-1 (cm-1)-1".into();
        let message = validate_satellite("goes", &radiance)
            .expect_err("a radiance band")
            .to_string();
        assert!(
            message.contains(
                "recipe 'night_microphysics' reads brightness temperatures in K, but ABI \
                 band 7 is 'ir_3_9' in 'mW m-2 sr-1 (cm-1)-1'"
            ),
            "{message}"
        );

        // `validate_satellite` rejects an unknown provider before any
        // composite; the recipe resolution refuses one on its own too, so
        // a provider added later without brightness temperatures (GMGSI's
        // 8-bit counts) cannot reach a recipe.
        let mut counts = bands_config("goes-r", &ABI, recipe);
        counts.provider = "gmgsi".into();
        let message = super::satellite_composite_def("goes", &counts, &counts.composites[0])
            .expect_err("no brightness temperatures")
            .to_string();
        assert!(
            message.contains(
                "recipe 'night_microphysics' reads ABI or AHI brightness temperatures, which \
                 provider 'gmgsi' does not serve"
            ),
            "{message}"
        );
    }

    /// A misspelt key in a composite fails the load instead of silently
    /// falling back to a default.
    #[test]
    fn unknown_composite_keys_fail_to_parse() {
        for composites in [
            "[[composites]]\nname = \"rgb\"\ncolour = \"red\"",
            r#"[[composites]]
               name = "rgb"
               red = { parameter = "wv_6_2", min = 0.0, max = 1.0, gama = 2.0 }"#,
        ] {
            let message = config(composites).expect_err("unknown key").to_string();
            assert!(message.contains("unknown field"), "{message}");
        }
    }
}

#[cfg(test)]
mod netcdf_tests {
    use super::{validate_netcdf, NetcdfAccess, NetcdfConfig, ServerConfig};

    fn netcdf(toml: &str) -> Result<NetcdfConfig, toml::de::Error> {
        toml::from_str(toml)
    }

    fn error(toml: &str) -> String {
        let cfg = netcdf(toml).expect("parses");
        validate_netcdf("meps", &cfg)
            .expect_err("invalid")
            .to_string()
    }

    #[test]
    fn defaults_and_a_full_table() {
        let cfg = netcdf(r#"data_path = " testdata/meps-netcdf ""#).unwrap();
        assert_eq!(cfg.data_path.as_deref(), Some("testdata/meps-netcdf"));
        assert_eq!(
            (
                cfg.max_runs,
                cfg.max_files,
                cfg.poll_interval_secs,
                cfg.member
            ),
            (4, 1024, 60, 0)
        );
        assert!(cfg.variables.is_none() && cfg.titles.is_empty());
        assert!(cfg.derive_per_step, "per-step amounts are on by default");
        validate_netcdf("meps", &cfg).unwrap();
        let cfg = netcdf(
            r#"
            data_path = "/data/meps"
            filename_template = "meps_sfc_{lead}_%Y%m%dT{run}Z.nc"
            variables = ["air_temperature_2m", "precipitation_amount_acc"]
            titles = { precipitation_amount_acc = "Precipitation since run start" }
            member = 2
            max_runs = 2
            max_files = 200
            poll_interval_secs = 30
            derive_per_step = false
            "#,
        )
        .unwrap();
        assert!(!cfg.derive_per_step);
        validate_netcdf("meps", &cfg).unwrap();
    }

    #[test]
    fn mistakes_are_load_errors() {
        // A mistyped key would otherwise serve every variable.
        assert!(netcdf("data_path = \"d\"\nvariable = [\"t\"]").is_err());
        assert!(error("max_runs = 4").contains("data_path"));
        assert!(error("data_path = \"\"").contains("data_path"));
        assert!(error("data_path = \"d\"\nfilename_template = \"\"").contains("filename_template"));
        assert!(error("data_path = \"d\"\nmax_runs = 0").contains("max_runs"));
        assert!(error("data_path = \"d\"\nmax_files = 0").contains("max_files"));
        assert!(error("data_path = \"d\"\npoll_interval_secs = 0").contains("poll_interval"));
        assert!(error("data_path = \"d\"\nvariables = []").contains("variables"));
        assert!(error("data_path = \"d\"\nvariables = [\"t\", \"t\"]").contains("twice"));
        assert!(error("data_path = \"d\"\nvariables = [\" t\"]").contains("spaces"));
        let titled = "data_path = \"d\"\nvariables = [\"t\"]\ntitles = { p = \"P\" }";
        assert!(error(titled).contains("not in"));
        assert!(error("data_path = \"d\"\ntitles = { t = \" \" }").contains("empty"));
    }

    /// MEPS on thredds.met.no, as the disabled example configures it.
    const REMOTE: &str = r#"
        data_path = "https://thredds.met.no/thredds/fileServer/meps25epsarchive/"
        prefix_pattern = "%Y/%m/%d/{run}/member_00/"
        filename_template = "meps_sfc_{lead}_%Y%m%dT{run}Z.nc"
        run_hours = [0, 3, 6, 9, 12, 15, 18, 21]
        leads = [0, 1, 2]
        time_window = "-PT12H"
        variables = ["air_temperature_2m", "precipitation_amount_acc"]
        prewarm_variables = ["air_temperature_2m"]
        "#;

    /// The catalog of the same directory as [`REMOTE`]'s `data_path`.
    const CATALOG: &str =
        r#"catalog_url = " https://thredds.met.no/thredds/catalog/meps25epsarchive/catalog.xml ""#;

    #[test]
    fn a_remote_source_takes_its_template_fields() {
        let cfg = netcdf(REMOTE).unwrap();
        assert!(cfg.is_remote());
        validate_netcdf("meps", &cfg).unwrap();
        let cfg = netcdf(&format!(
            "{REMOTE}\nmin_age = \"PT5M\"\nrun_grace = \"PT1H\""
        ))
        .unwrap();
        validate_netcdf("meps", &cfg).unwrap();
        // The catalog route (#1170) takes the same template fields.
        let cfg = netcdf(&format!("{REMOTE}\n{CATALOG}")).unwrap();
        assert_eq!(
            cfg.catalog_url.as_deref(),
            Some("https://thredds.met.no/thredds/catalog/meps25epsarchive/catalog.xml")
        );
        validate_netcdf("meps", &cfg).unwrap();
        assert!(netcdf("data_path = \"HTTPS://thredds.met.no/x/\"")
            .unwrap()
            .is_remote());
        assert!(!netcdf("data_path = \"testdata/meps-netcdf\"")
            .unwrap()
            .is_remote());
    }

    #[test]
    fn remote_mistakes_are_load_errors() {
        let without = |key: &str| {
            REMOTE
                .lines()
                .filter(|line| !line.trim_start().starts_with(key))
                .collect::<Vec<_>>()
                .join("\n")
        };
        let with = |line: &str| format!("{}\n{line}", without(line.split('=').next().unwrap()));
        assert!(error(&without("filename_template")).contains("filename_template"));
        assert!(error(&without("run_hours")).contains("run_hours"));
        assert!(error(&with("run_hours = [24]")).contains("run_hours"));
        assert!(error(&with("run_hours = [3, 3]")).contains("twice"));
        assert!(error(&without("leads")).contains("leads"));
        assert!(error(&with("leads = []")).contains("leads"));
        assert!(error(&with("leads = [100]")).contains("two digits"));
        assert!(error(&with("leads = [1, 1]")).contains("twice"));
        let no_lead = format!(
            "{}\nfilename_template = \"meps_sfc_%Y%m%dT{{run}}Z.nc\"",
            without("filename_template")
        );
        assert!(error(&no_lead).contains("{lead}"));
        assert!(error(&without("time_window")).contains("time_window"));
        assert!(error(&with("time_window = \"12h\"")).contains("time_window"));
        assert!(error(&with("min_age = \"-PT5M\"")).contains("min_age"));
        assert!(error(&with("run_grace = \"P1M\"")).contains("run_grace"));
        assert!(error(&with("prewarm_variables = [\"x_wind_10m\"]")).contains("not in"));
        let twice = "prewarm_variables = [\"air_temperature_2m\", \"air_temperature_2m\"]";
        assert!(error(&with(twice)).contains("twice"));
        // A catalog replaces the HEADs, not the template that names the files.
        let catalog = |extra: &str| format!("{REMOTE}\n{extra}");
        let without_template = format!("{}\n{CATALOG}", without("filename_template"));
        assert!(error(&without_template).contains("needs a filename_template"));
        assert!(error(&format!("{}\n{CATALOG}", without("run_hours"))).contains("run_hours"));
        for (url, why) in [
            (
                "ftp://thredds.met.no/thredds/catalog/x/catalog.xml",
                "http(s) URL",
            ),
            (
                "https://thredds.met.no/thredds/catalog/x/catalog.html",
                ".html page",
            ),
            ("https://thredds.met.no/thredds/catalog/x/", ".xml"),
            ("https://thredds.met.no", ".xml"),
            (
                "https://thredds.met.no/thredds/catalog/x/catalog.xml?dataset=a",
                "query",
            ),
        ] {
            let message = error(&catalog(&format!("catalog_url = \"{url}\"")));
            assert!(
                message.contains("catalog_url") && message.contains(why),
                "{url}: {message}"
            );
        }
        // The template fields are remote only, and other schemes are refused.
        assert!(error("data_path = \"d\"\nrun_hours = [0]").contains("http(s) data_path only"));
        assert!(error(&format!("data_path = \"d\"\n{CATALOG}")).contains("data_path only"));
        assert!(error("data_path = \"d\"\nprewarm_variables = [\"t\"]").contains("only"));
        assert!(error("data_path = \"s3://bucket/meps\"").contains("neither"));
    }

    /// `access = "opendap"` (#1264) reads an OPeNDAP directory found
    /// through its THREDDS catalogs: without a catalog_url there is no way
    /// to find its files, a query in data_path would collide with the
    /// constraints, and on a local directory, or as any other word, it is
    /// a load error.
    #[test]
    fn opendap_access_needs_a_catalog() {
        let opendap = REMOTE.replace("fileServer", "dodsC");
        let with = |base: &str, extra: &str| format!("{base}\n{extra}\naccess = \"opendap\"");
        let cfg = netcdf(&with(&opendap, CATALOG)).unwrap();
        assert_eq!(cfg.access(), NetcdfAccess::Opendap);
        validate_netcdf("meps", &cfg).unwrap();
        assert_eq!(netcdf(REMOTE).unwrap().access(), NetcdfAccess::Http);
        let http = netcdf(&format!("{REMOTE}\naccess = \"http\"")).unwrap();
        assert_eq!(http.access, Some(NetcdfAccess::Http));
        validate_netcdf("meps", &http).unwrap();

        let message = error(&with(&opendap, ""));
        assert!(message.contains("needs a catalog_url"), "{message}");
        let query = opendap.replace("meps25epsarchive/\"", "meps25epsarchive/?x=1\"");
        let message = error(&with(&query, CATALOG));
        assert!(message.contains("no query"), "{message}");
        let message = error("data_path = \"d\"\naccess = \"opendap\"");
        assert!(
            message.contains("access applies to an http(s)"),
            "{message}"
        );
        assert!(error("data_path = \"d\"\naccess = \"http\"").contains("data_path only"));
        assert!(netcdf(&format!("{REMOTE}\naccess = \"dap4\"")).is_err());
    }

    #[test]
    fn the_engine_type_and_its_table_go_together() {
        let config = |engine: &str, table: bool| {
            let table = if table {
                "[collections.netcdf]\ndata_path = \"testdata/meps-netcdf\""
            } else {
                ""
            };
            format!(
                r#"
                [server]
                host = "127.0.0.1"
                port = 8000

                [[collections]]
                id = "meps"
                title = "MEPS"
                description = "MEPS"
                data_path = "testdata/weather.csv"
                engine_type = "{engine}"
                apis = ["wms"]
                {table}
                "#
            )
        };
        let validate = |toml: &str| toml::from_str::<ServerConfig>(toml).unwrap().validate();
        validate(&config("netcdf", true)).unwrap();
        let error = validate(&config("netcdf", false)).unwrap_err().to_string();
        assert!(error.contains("requires a [collections.netcdf]"), "{error}");
        let error = validate(&config("csv", true)).unwrap_err().to_string();
        assert!(error.contains("[collections.netcdf] is set"), "{error}");
    }

    /// #1619: an `[odim]` table that names none of them registers up to 256
    /// sites, forgets none
    /// and takes a volume's `NOD` from its file alone.
    #[test]
    fn odim_site_settings_default_to_a_cap_and_no_key_check() {
        let odim: super::OdimConfig = toml::from_str("").unwrap();
        assert_eq!((odim.max_sites, odim.nod_key_pattern), (256, None));
        assert_eq!(odim.forget_sites_after, None);
        let odim: super::OdimConfig = toml::from_str(
            "max_sites = 12\nnod_key_pattern = \"{nod}/*\"\nforget_sites_after = \"P7D\"",
        )
        .unwrap();
        assert_eq!(odim.forget_sites_after.as_deref(), Some("P7D"));
        assert_eq!(odim.max_sites, 12);
        assert_eq!(odim.nod_key_pattern.as_deref(), Some("{nod}/*"));
    }
}
