//! CAP data sources: a local directory of `.xml` files, or an Atom/RSS feed
//! whose entries link to individual CAP documents.
//!
//! Both go through `ds-storage` (the sync object-store bridge), so this module
//! must only ever be driven from the background poll runtime — never a request
//! handler, never a rayon pool (`feedback_storage_sync_bridge_misuse`). Both
//! fetch their CAP documents with `DataStore::get_many` (bounded concurrency,
//! per-object timeout) rather than a sequential blocking loop, in chunks of
//! [`FETCH_CHUNK`] that are parsed before the next is fetched.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use quick_xml::events::Event;
use quick_xml::{Reader, XmlVersion};
use url::Url;

use ds_core::error::DataServerError;
use ds_core::redact::SourceUrl;
use ds_core::temp_files;
use ds_storage::bytes::Bytes;
use ds_storage::object_store::path::Path as ObjectPath;
use ds_storage::{build_http_store, build_store, DataStore, DocumentRequest, FetchBudget};

use crate::parser::{parse_document, CapAlert};
use crate::wis2::Wis2CapSource;

/// Per-object byte cap for a CAP document / feed index (geometry-bomb guard).
const MAX_DOC_BYTES: u64 = 8 * 1024 * 1024;
/// Concurrency for the bounded `get_many` fetches.
const FETCH_CONCURRENCY: usize = 8;
/// Documents per `get_many` call. `get_many` holds a whole batch's bodies
/// until it returns, so this, not the length of the feed or the directory,
/// bounds the document bytes held at once (at most `FETCH_CHUNK` ×
/// [`MAX_DOC_BYTES`]): each chunk is parsed and its bodies dropped before the
/// next is fetched, as engine-bufr does.
const FETCH_CHUNK: usize = FETCH_CONCURRENCY;
/// Cap on `.xml` files pulled from a local directory per scan.
const MAX_LOCAL_FILES: usize = 50_000;
/// Cap on entry links followed from a feed index per fetch.
const MAX_FEED_ENTRIES: usize = 2_000;
/// Cap on query-bearing entry links, tighter than [`MAX_FEED_ENTRIES`]: each
/// is a request a server computes, not a file it serves.
const MAX_QUERY_ENTRIES: usize = 64;
/// How long one poll goes on starting chunks of query-bearing links (#1613).
/// A chunk takes up to 30 s, [`FetchBudget::Request`], when its host hangs,
/// so they hold a poll for at most this and 30 s more. Links not started by
/// then keep their last good copy, as failed ones do.
const QUERY_LINKS_BUDGET: Duration = Duration::from_secs(120);

/// A resolved CAP data source. Constructed without any network I/O; the actual
/// scan/fetch happens in [`Source::load_at`].
pub enum Source {
    /// Local directory of CAP `.xml` files.
    Local {
        store: DataStore,
        base: ObjectPath,
        cache: Mutex<DocumentCache>,
    },
    /// Atom/RSS feed index → linked CAP documents.
    Feed {
        /// The collection the feed is for, which names it on the stores of
        /// the documents' origins, built per fetch.
        collection: String,
        cache: Mutex<DocumentCache>,
        index_store: DataStore,
        index_path: ObjectPath,
        feed_url: String,
        /// SSRF allowlist of extra URL prefixes (the feed's own origin is always
        /// allowed); see [`CapConfig::feed_allowlist`](ds_core::config::CapConfig).
        allowlist: Vec<SourceUrl>,
    },
    /// WIS2 Global Broker subscription: alerts pushed as notifications and
    /// accumulated in memory (see [`crate::wis2`]). `load()` is a snapshot of
    /// the accumulator — no I/O; the broker task feeds it from `poll_loop`.
    Wis2 {
        source: Arc<Wis2CapSource>,
        topics: Vec<String>,
    },
}

impl Source {
    /// Build the source's object store(s) for collection `collection_id`.
    /// No network calls — only client setup.
    pub fn build(
        collection_id: &str,
        data_path: Option<&str>,
        feed_url: Option<&str>,
        feed_allowlist: &[SourceUrl],
    ) -> Result<Self, DataServerError> {
        match (data_path, feed_url) {
            (Some(path), None) => {
                let (store, base) = build_store(path)?;
                Ok(Source::Local {
                    store: store.for_collection(collection_id),
                    base,
                    cache: Mutex::default(),
                })
            }
            (None, Some(url)) => {
                let (index_store, index_path) = build_http_store(url)?;
                Ok(Source::Feed {
                    collection: collection_id.to_string(),
                    cache: Mutex::default(),
                    index_store: index_store.for_collection(collection_id),
                    index_path,
                    feed_url: url.to_string(),
                    allowlist: feed_allowlist.to_vec(),
                })
            }
            _ => Err(DataServerError::Config(
                "cap source requires exactly one of data_path or feed_url".into(),
            )),
        }
    }

    /// A short human label for logging.
    pub fn label(&self) -> String {
        match self {
            Source::Local { base, .. } => format!("local dir '{base}'"),
            Source::Feed { feed_url, .. } => format!("feed '{}'", ds_core::redact::url(feed_url)),
            Source::Wis2 { topics, .. } => format!("wis2 {} topic filter(s)", topics.len()),
        }
    }

    /// Fetch and parse every CAP document this source exposes (WIS2: the
    /// accumulated set after eviction as of `now`).
    pub fn load_at(
        &self,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<SourceLoad, DataServerError> {
        match self {
            Source::Local { store, base, cache } => load_local(store, base, cache),
            Source::Feed {
                collection,
                cache,
                index_store,
                index_path,
                feed_url,
                allowlist,
            } => load_feed(
                collection,
                index_store,
                index_path,
                feed_url,
                allowlist,
                cache,
            ),
            Source::Wis2 { source, .. } => Ok(SourceLoad {
                alerts: source.snapshot(now),
                failed_documents: 0,
            }),
        }
    }

    /// The WIS2 accumulator, when this is a WIS2 source.
    pub fn wis2(&self) -> Option<&Arc<Wis2CapSource>> {
        match self {
            Source::Wis2 { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// List `.xml` files under `base`, fetch them (bounded), and parse each. A
/// publisher's in-progress `.name.xml` is skipped: it would parse truncated
/// and count as a failed document (#1009). So is a file in a hidden folder
/// below `base`, such as rsync `--delay-updates`' `.~tmp~/`: the listing
/// walks subfolders (#1029).
fn load_local(
    store: &DataStore,
    base: &ObjectPath,
    cache: &Mutex<DocumentCache>,
) -> Result<SourceLoad, DataServerError> {
    let mut paths: Vec<ObjectPath> = store
        .list(base)?
        .into_iter()
        .map(|m| m.location)
        .filter(|p| {
            p.as_ref().to_ascii_lowercase().ends_with(".xml")
                && !temp_files::is_temporary_below(base.as_ref(), p.as_ref())
        })
        .collect();
    paths.sort_unstable();
    if paths.len() > MAX_LOCAL_FILES {
        tracing::warn!(
            "cap local scan capped at {MAX_LOCAL_FILES} of {} .xml files",
            paths.len()
        );
        paths.truncate(MAX_LOCAL_FILES);
    }
    let documents = fetch_and_parse(store, &paths, "");
    Ok(cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .update(documents))
}

/// Fetch the feed index, extract CAP document links, and fetch + parse them,
/// for collection `collection`.
fn load_feed(
    collection: &str,
    index_store: &DataStore,
    index_path: &ObjectPath,
    feed_url: &str,
    allowlist: &[SourceUrl],
    cache: &Mutex<DocumentCache>,
) -> Result<SourceLoad, DataServerError> {
    // Both index and document fetches use ds-storage's no-redirect HTTP
    // connector. The entry allowlist below validates linked request URLs;
    // redirects cannot bypass that boundary (#431).
    // Fetch the index through the size-guarded path (the GET's advertised
    // size is checked against MAX_DOC_BYTES before any of its body is
    // buffered, and the body may not run past it), so an oversized feed
    // can't grow the heap before a post-hoc length check — the same cap the
    // entry fetches use.
    let index_bytes = match index_store
        .get_many(std::slice::from_ref(index_path), 1, Some(MAX_DOC_BYTES))?
        .into_iter()
        .next()
    {
        Some(Ok(bytes)) => bytes,
        Some(Err(e)) => return Err(e),
        None => {
            return Err(DataServerError::Engine(
                "empty CAP feed fetch result".into(),
            ))
        }
    };
    let index_xml = String::from_utf8_lossy(&index_bytes);
    validate_feed(&index_xml)?;

    let shown = ds_core::redact::url(feed_url);
    let base = Url::parse(feed_url)
        .map_err(|e| DataServerError::Engine(format!("invalid cap feed_url '{shown}': {e}")))?;
    let feed_origin = origin_of(&base);
    let links = extract_feed_links(&index_xml);

    // Resolve to absolute URLs, SSRF-filter, dedup, and cap. An entry is fetched
    // only if it shares the feed's exact origin (scheme+host+port) or matches a
    // configured allowlist prefix — so a compromised feed can't redirect the
    // server to cloud-metadata / internal hosts (mirrors STAC's allowlist).
    let mut resolved: Vec<Url> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut blocked = 0usize;
    for link in links {
        if let Ok(abs) = base.join(&link) {
            if !matches!(abs.scheme(), "http" | "https") {
                continue;
            }
            if !is_allowed_entry(&abs, &feed_origin, allowlist) {
                blocked += 1;
                continue;
            }
            if seen.insert(abs.as_str().to_string()) {
                resolved.push(abs);
                if resolved.len() >= MAX_FEED_ENTRIES {
                    tracing::warn!("cap feed entry links capped at {MAX_FEED_ENTRIES}");
                    break;
                }
            }
        }
    }
    if blocked > 0 {
        tracing::warn!(
            "cap feed '{shown}': dropped {blocked} cross-origin entry link(s) not on the \
             feed origin or allowlist (SSRF guard)"
        );
    }

    if resolved.is_empty() {
        tracing::warn!("cap feed '{shown}' yielded no CAP document links");
        return Ok(cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .update(Vec::new()));
    }

    // Group URLs by origin so each origin's docs fetch via one bounded batch
    // per chunk. An object-store path can't carry a query string, so URLs with
    // one are fetched as documents (`get_query_documents`), capped tighter
    // than the overall entry cap.
    let mut by_origin: BTreeMap<String, Vec<ObjectPath>> = BTreeMap::new();
    let mut with_query: BTreeMap<String, Vec<QueryLink>> = BTreeMap::new();
    let mut query_total = 0usize;
    for u in &resolved {
        let origin = origin_of(u);
        let path = ObjectPath::from(u.path().trim_start_matches('/'));
        if let Some(query) = u.query() {
            query_total += 1;
            if query_total <= MAX_QUERY_ENTRIES {
                with_query.entry(origin).or_default().push(QueryLink {
                    url: u.to_string(),
                    request: DocumentRequest {
                        path,
                        query: Some(query.to_string()),
                    },
                });
            }
        } else {
            by_origin.entry(origin).or_default().push(path);
        }
    }
    if query_total > MAX_QUERY_ENTRIES {
        tracing::warn!(
            "cap feed '{shown}': {query_total} query-bearing entry links — only the first \
             {MAX_QUERY_ENTRIES} are fetched"
        );
    }

    // One HTTP client per origin per poll. After the SSRF filter the common case
    // is a single origin (the feed's own), so this is one client per poll cycle
    // (every `poll_interval_secs`, default 300s) — negligible. `DataStore` has no
    // cross-call client reuse; pooling across polls is a future optimisation.
    let mut documents = Vec::new();
    for (origin, paths) in by_origin {
        match build_http_store(&origin) {
            Ok((store, _)) => {
                let store = store.for_collection(collection);
                documents.extend(fetch_and_parse(&store, &paths, &origin))
            }
            Err(e) => {
                tracing::warn!("cap feed: cannot build store for origin '{origin}': {e}");
                documents.extend(paths.iter().map(|p| (format!("{origin}/{p}"), None)));
            }
        }
    }
    let until = Instant::now() + QUERY_LINKS_BUDGET;
    for (origin, links) in with_query {
        match build_http_store(&origin) {
            Ok((store, _)) => {
                let store = store.for_collection(collection);
                documents.extend(fetch_query_links(&store, &links, until));
            }
            Err(e) => {
                tracing::warn!("cap feed: cannot build store for origin '{origin}': {e}");
                documents.extend(links.into_iter().map(|link| (link.url, None)));
            }
        }
    }

    Ok(cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .update(documents))
}

/// Last good document copies. A failed GET keeps that document's previous
/// alerts; an object absent from a successfully read index is actually removed.
#[derive(Default)]
pub struct DocumentCache {
    documents: BTreeMap<String, Vec<CapAlert>>,
}

pub struct SourceLoad {
    pub alerts: Vec<CapAlert>,
    pub failed_documents: usize,
}

type DocumentResult = (String, Option<Vec<CapAlert>>);

impl DocumentCache {
    fn update(&mut self, results: Vec<DocumentResult>) -> SourceLoad {
        let listed: std::collections::HashSet<_> =
            results.iter().map(|(key, _)| key.as_str()).collect();
        self.documents
            .retain(|key, _| listed.contains(key.as_str()));
        let mut failed_documents = 0;
        for (key, result) in results {
            if let Some(alerts) = result {
                self.documents.insert(key, alerts);
            } else {
                failed_documents += 1;
            }
        }
        SourceLoad {
            alerts: self.documents.values().flatten().cloned().collect(),
            failed_documents,
        }
    }
}

/// Fetch documents concurrently, retaining an explicit failure for each URL.
fn fetch_and_parse(store: &DataStore, paths: &[ObjectPath], origin: &str) -> Vec<DocumentResult> {
    fetch_and_parse_with(paths, origin, |chunk| {
        store.get_many(chunk, FETCH_CONCURRENCY, Some(MAX_DOC_BYTES))
    })
}

/// One chunk's fetched bodies, in its path order, or the failure of the
/// whole chunk.
type FetchedChunk = Result<Vec<Result<Bytes, DataServerError>>, DataServerError>;

/// [`fetch_and_parse`] over `fetch`, called with at most [`FETCH_CHUNK`]
/// paths at a time. Each chunk's bodies are parsed and dropped before the
/// next chunk is fetched, so at most one chunk's bodies are held at once; a
/// chunk that fails fails its own documents only.
fn fetch_and_parse_with(
    paths: &[ObjectPath],
    origin: &str,
    fetch: impl FnMut(&[ObjectPath]) -> FetchedChunk,
) -> Vec<DocumentResult> {
    fetch_in_chunks(
        paths,
        |path| format!("{origin}/{path}"),
        |path| path.to_string(),
        fetch,
    )
}

/// A feed link with a query string: its whole URL, which names it in the
/// cache and may hold a token, and its request on its origin's store.
struct QueryLink {
    url: String,
    request: DocumentRequest,
}

/// Fetch and parse one origin's query-bearing links, [`FETCH_CHUNK`] at a
/// time and at once, starting no chunk after `until`.
fn fetch_query_links(
    store: &DataStore,
    links: &[QueryLink],
    until: Instant,
) -> Vec<DocumentResult> {
    fetch_in_chunks(
        links,
        |link| link.url.clone(),
        |link| ds_core::redact::url(&link.url),
        |chunk| {
            if Instant::now() >= until {
                return Err(DataServerError::Storage(format!(
                    "{} query-bearing links not fetched: this poll's {} s for them are over",
                    chunk.len(),
                    QUERY_LINKS_BUDGET.as_secs()
                )));
            }
            let requests: Vec<_> = chunk.iter().map(|link| link.request.clone()).collect();
            store.get_query_documents(
                &requests,
                FETCH_CONCURRENCY,
                MAX_DOC_BYTES,
                FetchBudget::Request,
            )
        },
    )
}

/// The one chunked fetch: `fetch` is called with at most [`FETCH_CHUNK`]
/// items at a time, whose bodies are parsed and dropped before the next
/// call. `key` names an item's document in the cache, `label` in the log.
fn fetch_in_chunks<T>(
    items: &[T],
    key: impl Fn(&T) -> String,
    label: impl Fn(&T) -> String,
    mut fetch: impl FnMut(&[T]) -> FetchedChunk,
) -> Vec<DocumentResult> {
    let mut documents = Vec::with_capacity(items.len());
    for chunk in items.chunks(FETCH_CHUNK) {
        match fetch(chunk) {
            Ok(results) => documents.extend(chunk.iter().zip(results).map(|(item, result)| {
                let label = label(item);
                let parsed = match result {
                    Ok(bytes) => parse_bytes(&bytes, &label),
                    Err(e) => {
                        tracing::warn!("cap: fetch of '{label}' failed: {e}");
                        None
                    }
                };
                (key(item), parsed)
            })),
            Err(e) => {
                tracing::warn!("cap: batch fetch failed: {e}");
                documents.extend(chunk.iter().map(|item| (key(item), None)))
            }
        }
    }
    documents
}

fn parse_bytes(bytes: &[u8], label: &str) -> Option<Vec<CapAlert>> {
    if let Err(e) = std::str::from_utf8(bytes) {
        tracing::warn!("cap: '{label}' is not valid UTF-8 ({e}) — parsing lossily; free-text fields may be garbled");
    }
    let xml = String::from_utf8_lossy(bytes);
    match parse_document(&xml) {
        Ok(parsed) if !parsed.is_empty() => Some(parsed),
        Ok(_) => {
            tracing::warn!("cap: '{label}' contained no CAP alerts");
            None
        }
        Err(e) => {
            tracing::warn!("cap: parse of '{label}' failed: {e}");
            None
        }
    }
}

/// Never interpret a truncated index or an HTML error response as an empty
/// alert feed. Link extraction remains tolerant of individual malformed links.
fn validate_feed(xml: &str) -> Result<(), DataServerError> {
    let mut reader = Reader::from_str(xml);
    let mut depth = 0usize;
    let mut root = None;
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                if root.is_none() {
                    root = Some(local(e.local_name().as_ref()));
                }
                depth += 1;
            }
            Ok(Event::Empty(e)) if root.is_none() => {
                root = Some(local(e.local_name().as_ref()));
            }
            Ok(Event::End(_)) => {
                depth = depth.saturating_sub(1);
            }
            Ok(Event::Eof) => break,
            Err(e) => {
                return Err(DataServerError::Engine(format!(
                    "invalid CAP feed XML: {e}"
                )))
            }
            _ => {}
        }
    }
    if depth != 0 || !matches!(root.as_deref(), Some("feed" | "rss" | "RDF")) {
        return Err(DataServerError::Engine(
            "invalid or incomplete CAP feed index".into(),
        ));
    }
    Ok(())
}

fn origin_of(u: &Url) -> String {
    match u.port() {
        Some(p) => format!("{}://{}:{}", u.scheme(), u.host_str().unwrap_or(""), p),
        None => format!("{}://{}", u.scheme(), u.host_str().unwrap_or("")),
    }
}

/// SSRF gate: an entry link may be fetched only if it shares the feed's **exact**
/// origin (compared as origin strings, never a prefix — `https://feed` must not
/// admit `https://feed.evil.com`) or starts with a configured allowlist prefix
/// (the operator's explicit opt-in, mirroring STAC's allowlist semantics).
fn is_allowed_entry(u: &Url, feed_origin: &str, allowlist: &[SourceUrl]) -> bool {
    origin_of(u) == feed_origin || allowlist.iter().any(|p| u.as_str().starts_with(p.as_str()))
}

/// Extract candidate CAP-document links from an Atom/RSS feed index.
///
/// One link per `<entry>` (Atom) / `<item>` (RSS): a `<link>` whose `type`
/// names `cap+xml` wins; otherwise the first `<link href>` / `<link>` text /
/// `<id>` / `<guid>` that looks like a URL. Links are returned raw (possibly
/// relative) — the caller resolves them against the feed base.
pub fn extract_feed_links(xml: &str) -> Vec<String> {
    let mut reader = Reader::from_str(xml);
    // No `trim_text(true)` — see `parser::parse_document` for why per-event
    // trimming is wrong once entity references split a text node. Each leaf is
    // trimmed whole below.
    let mut links: Vec<String> = Vec::new();
    let mut in_entry = false;
    // Per-entry candidate state.
    let mut cap_typed: Option<String> = None;
    let mut fallback: Option<String> = None;
    let mut text = String::new();
    let mut cur_elem = String::new();

    let pick_link = |e: &quick_xml::events::BytesStart,
                     cap_typed: &mut Option<String>,
                     fallback: &mut Option<String>| {
        let mut href: Option<String> = None;
        let mut typ: Option<String> = None;
        let mut rel: Option<String> = None;
        for attr in e.attributes().flatten() {
            let key = attr.key.local_name().as_ref().to_owned();
            // Replaces the deprecated `unescape_value`; also applies XML
            // attribute-value normalization. `Implicit1_0` — the declaration is
            // not inspected and 1.0 is the assumed default (see `parser`).
            let val = attr
                .normalized_value(XmlVersion::Implicit1_0)
                .map(|v| v.into_owned())
                .unwrap_or_default();
            match key.as_str() {
                "href" => href = Some(val),
                "type" => typ = Some(val.to_ascii_lowercase()),
                "rel" => rel = Some(val.to_ascii_lowercase()),
                _ => {}
            }
        }
        if let Some(h) = href {
            if typ.as_deref().is_some_and(|t| t.contains("cap")) {
                cap_typed.get_or_insert(h);
            } else if rel.as_deref().map(|r| r == "alternate").unwrap_or(true) {
                // alternate or unspecified rel — a usable fallback.
                fallback.get_or_insert(h);
            }
        }
    };

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let name = local(e.local_name().as_ref());
                if name == "entry" || name == "item" {
                    in_entry = true;
                    cap_typed = None;
                    fallback = None;
                } else if in_entry && name == "link" {
                    pick_link(&e, &mut cap_typed, &mut fallback);
                }
                cur_elem = name;
                text.clear();
            }
            Ok(Event::Empty(e)) => {
                // Atom `<link .../>` is an empty element.
                let name = local(e.local_name().as_ref());
                if in_entry && name == "link" {
                    pick_link(&e, &mut cap_typed, &mut fallback);
                }
            }
            Ok(Event::Text(e)) => text.push_str(&e.xml10_content()),
            // A `<link>https://host/a&amp;b</link>` arrives as three events
            // since quick-xml 0.38; without this the URL loses its `&`.
            Ok(Event::GeneralRef(r)) => crate::parser::push_general_ref(&mut text, &r),
            Ok(Event::End(e)) => {
                let name = local(e.local_name().as_ref());
                if in_entry {
                    // RSS <link>text</link>, or <id>/<guid> URLs as fallbacks.
                    let leaf = text.trim();
                    if (cur_elem == "link" || cur_elem == "id" || cur_elem == "guid")
                        && looks_like_url(leaf)
                    {
                        fallback.get_or_insert_with(|| leaf.to_string());
                    }
                    if name == "entry" || name == "item" {
                        if let Some(l) = cap_typed.take().or_else(|| fallback.take()) {
                            links.push(l);
                        }
                        in_entry = false;
                    }
                }
                text.clear();
            }
            Ok(Event::Eof) => break,
            Err(_) => break, // tolerate malformed feeds: return what we have
            _ => {}
        }
    }
    links
}

/// An element's local name; quick-xml >= 0.42 hands names over as `str`.
fn local(name: &str) -> String {
    name.to_owned()
}

fn looks_like_url(s: &str) -> bool {
    s.starts_with("http://") || s.starts_with("https://")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn flood_document() -> Vec<u8> {
        std::fs::read(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../testdata/cap/helsinki-flood.xml"),
        )
        .unwrap()
    }

    /// A fetched body that counts itself live until it is dropped.
    struct Counted {
        body: Vec<u8>,
        live: Arc<AtomicUsize>,
    }

    impl AsRef<[u8]> for Counted {
        fn as_ref(&self) -> &[u8] {
            &self.body
        }
    }

    impl Drop for Counted {
        fn drop(&mut self) {
            self.live.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// Documents are fetched `FETCH_CHUNK` at a time, and each chunk's bodies
    /// are parsed and dropped before the next chunk is fetched, so no more
    /// than one chunk's bodies are ever held at once. Every document keeps
    /// its own key and result, in order.
    #[test]
    fn documents_are_fetched_and_parsed_one_chunk_at_a_time() {
        let doc = flood_document();
        let n = FETCH_CHUNK * 2 + 3;
        let paths: Vec<ObjectPath> = (0..n)
            .map(|i| ObjectPath::from(format!("cap/{i:02}.xml")))
            .collect();
        let live = Arc::new(AtomicUsize::new(0));
        let mut peak = 0;
        let mut chunks = Vec::new();
        let documents = fetch_and_parse_with(&paths, "https://feed.example", |chunk| {
            assert_eq!(
                live.load(Ordering::SeqCst),
                0,
                "the bodies of the chunk before are dropped before this fetch"
            );
            chunks.push(chunk.len());
            let bodies = chunk
                .iter()
                .map(|_| {
                    live.fetch_add(1, Ordering::SeqCst);
                    Ok(Bytes::from_owner(Counted {
                        body: doc.clone(),
                        live: Arc::clone(&live),
                    }))
                })
                .collect();
            peak = peak.max(live.load(Ordering::SeqCst));
            Ok(bodies)
        });
        assert_eq!(chunks, [FETCH_CHUNK, FETCH_CHUNK, 3]);
        assert_eq!(peak, FETCH_CHUNK, "at most one chunk's bodies at once");
        assert_eq!(live.load(Ordering::SeqCst), 0, "and none once parsed");
        assert_eq!(documents.len(), n);
        for ((key, parsed), path) in documents.iter().zip(&paths) {
            assert_eq!(key, &format!("https://feed.example/{path}"));
            assert!(parsed.is_some(), "{path} parses");
        }
    }

    /// A chunk whose fetch fails as a whole fails its own documents only.
    #[test]
    fn a_failed_chunk_fails_only_its_own_documents() {
        let doc = flood_document();
        let paths: Vec<ObjectPath> = (0..FETCH_CHUNK + 1)
            .map(|i| ObjectPath::from(format!("{i:02}.xml")))
            .collect();
        let mut calls = 0;
        let documents = fetch_and_parse_with(&paths, "", |chunk| {
            calls += 1;
            if calls == 1 {
                return Err(DataServerError::Storage("batch failed".into()));
            }
            Ok(chunk.iter().map(|_| Ok(Bytes::from(doc.clone()))).collect())
        });
        let parsed: Vec<bool> = documents.iter().map(|(_, p)| p.is_some()).collect();
        let mut expected = vec![false; FETCH_CHUNK];
        expected.push(true);
        assert_eq!(parsed, expected);
    }

    /// A directory of more documents than one chunk loads every one of them
    /// through the chunked fetch.
    #[test]
    fn a_local_directory_larger_than_a_chunk_loads_every_document() {
        let doc = flood_document();
        let per_document = parse_document(&String::from_utf8_lossy(&doc))
            .unwrap()
            .len();
        let dir = tempfile::tempdir().unwrap();
        let n = FETCH_CHUNK * 2 + 1;
        for i in 0..n {
            std::fs::write(dir.path().join(format!("alert-{i:02}.xml")), &doc).unwrap();
        }
        let (store, base) = build_store(dir.path().to_str().unwrap()).unwrap();

        let load = load_local(&store, &base, &Mutex::default()).unwrap();
        assert_eq!(load.failed_documents, 0);
        assert_eq!(load.alerts.len(), n * per_document);
    }

    /// A publisher's in-progress `.name.xml`, truncated, next to a finished
    /// document is never fetched or parsed (#1009).
    #[test]
    fn local_load_skips_in_progress_names() {
        let doc = std::fs::read(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../testdata/cap/helsinki-flood.xml"),
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("helsinki-flood.xml"), &doc).unwrap();
        std::fs::write(dir.path().join(".helsinki-heat.xml"), &doc[..doc.len() / 2]).unwrap();
        let (store, base) = build_store(dir.path().to_str().unwrap()).unwrap();

        let load = load_local(&store, &base, &Mutex::default()).unwrap();
        assert_eq!(load.failed_documents, 0);
        assert!(!load.alerts.is_empty());
    }

    /// rsync `--delay-updates` stages documents under their final names in
    /// a `.~tmp~/` folder, and the listing walks subfolders: a truncated
    /// document there, at any depth, is never fetched or parsed, while a
    /// normal subfolder's document is (#1029).
    #[test]
    fn local_load_skips_documents_in_hidden_folders() {
        let doc = std::fs::read(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../testdata/cap/helsinki-flood.xml"),
        )
        .unwrap();
        let half = &doc[..doc.len() / 2];
        let dir = tempfile::tempdir().unwrap();
        for sub in [".~tmp~", "fi/.~tmp~"] {
            std::fs::create_dir_all(dir.path().join(sub)).unwrap();
        }
        std::fs::write(dir.path().join("fi/helsinki-flood.xml"), &doc).unwrap();
        std::fs::write(dir.path().join(".~tmp~/helsinki-heat.xml"), half).unwrap();
        std::fs::write(dir.path().join("fi/.~tmp~/espoo-heat.xml"), half).unwrap();
        let (store, base) = build_store(dir.path().to_str().unwrap()).unwrap();

        let load = load_local(&store, &base, &Mutex::default()).unwrap();
        assert_eq!(load.failed_documents, 0);
        assert!(!load.alerts.is_empty());
    }

    #[test]
    fn malformed_index_is_not_a_successful_empty_feed() {
        for xml in [
            "<feed><entry>",
            "<html>Unavailable</html>",
            "",
            "<feed><entry></feed>",
        ] {
            assert!(validate_feed(xml).is_err(), "{xml}");
        }
        for xml in ["<feed/>", "<feed></feed>", "<rss><channel/></rss>"] {
            assert!(validate_feed(xml).is_ok(), "{xml}");
        }
    }

    #[test]
    fn atom_prefers_cap_typed_link() {
        let atom = r#"<feed xmlns="http://www.w3.org/2005/Atom">
          <entry>
            <id>https://example.org/alerts/1</id>
            <link rel="alternate" type="text/html" href="https://example.org/alerts/1.html"/>
            <link type="application/cap+xml" href="https://example.org/alerts/1.cap.xml"/>
          </entry>
        </feed>"#;
        let links = extract_feed_links(atom);
        assert_eq!(
            links,
            vec!["https://example.org/alerts/1.cap.xml".to_string()]
        );
    }

    #[test]
    fn rss_link_text_keeps_escaped_ampersands() {
        // Same quick-xml 0.38+ split as in `parser` (#584). A feed whose item
        // link carries a query string is the common case, and losing the `&`
        // turns a working CAP URL into a 404 — the failure would surface far
        // downstream as "feed yields no alerts".
        let rss = r#"<rss version="2.0"><channel>
          <item><link>https://example.org/cap?id=9&amp;fmt=xml</link></item>
        </channel></rss>"#;
        assert_eq!(
            extract_feed_links(rss),
            vec!["https://example.org/cap?id=9&fmt=xml".to_string()]
        );
    }

    #[test]
    fn atom_falls_back_to_alternate_href() {
        let atom = r#"<feed xmlns="http://www.w3.org/2005/Atom">
          <entry>
            <id>tag:example.org,2026:1</id>
            <link href="cap/1.xml"/>
          </entry>
        </feed>"#;
        // Relative href kept raw for caller resolution.
        assert_eq!(extract_feed_links(atom), vec!["cap/1.xml".to_string()]);
    }

    #[test]
    fn rss_uses_item_link_text() {
        let rss = r#"<rss version="2.0"><channel>
          <title>feed</title>
          <link>https://example.org</link>
          <item><title>x</title><link>https://example.org/cap/9.xml</link></item>
        </channel></rss>"#;
        // The channel-level <link> is outside any <item>, so it is not collected.
        assert_eq!(
            extract_feed_links(rss),
            vec!["https://example.org/cap/9.xml".to_string()]
        );
    }

    #[test]
    fn ssrf_filter_allows_feed_origin_and_allowlist_only() {
        let feed_origin = "https://feeds.example.org";
        let allow = ["https://cdn.example.net/cap/".into()];
        let chk = |u: &str| is_allowed_entry(&Url::parse(u).unwrap(), feed_origin, &allow);
        // Same origin as the feed → allowed.
        assert!(chk("https://feeds.example.org/alerts/1.xml"));
        // Allowlisted prefix → allowed.
        assert!(chk("https://cdn.example.net/cap/1.xml"));
        // Cloud metadata / internal hosts → blocked.
        assert!(!chk("http://169.254.169.254/latest/meta-data/"));
        assert!(!chk("http://localhost:8080/admin"));
        // Look-alike host must NOT pass the exact-origin check (prefix-safety).
        assert!(!chk("https://feeds.example.org.evil.com/x.xml"));
        // Different scheme / non-default port is a different origin → blocked.
        assert!(!chk("http://feeds.example.org/alerts/1.xml"));
        assert!(!chk("https://feeds.example.org:8443/alerts/1.xml"));
        // An explicit *default* port is the same origin (the `url` crate
        // normalises `:443`/`:80` away), so it must still be allowed.
        assert!(chk("https://feeds.example.org:443/alerts/1.xml"));
    }

    #[test]
    fn multiple_entries_yield_multiple_links() {
        let atom = r#"<feed xmlns="http://www.w3.org/2005/Atom">
          <entry><link type="application/cap+xml" href="a.xml"/></entry>
          <entry><link type="application/cap+xml" href="b.xml"/></entry>
        </feed>"#;
        assert_eq!(extract_feed_links(atom), vec!["a.xml", "b.xml"]);
    }

    /// A feed server that answers each connection on a thread of its own:
    /// `/feed` links `links` query-bearing documents, and `/cap?id=N` holds
    /// its answer for `delay`, then sends the document chunked, without a
    /// `Content-Length`; `id=1` is over the document cap instead. Returns
    /// the feed's URL and the most documents asked for at once.
    fn slow_query_feed(links: usize, delay: Duration) -> (String, Arc<AtomicUsize>) {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let items: String = (0..links)
            .map(|i| format!("<item><link>{origin}/cap?id={i}&amp;token=s3cret</link></item>"))
            .collect();
        let feed = format!("<rss><channel>{items}</channel></rss>");
        let peak = Arc::new(AtomicUsize::new(0));
        let (active, seen) = (Arc::new(AtomicUsize::new(0)), Arc::clone(&peak));
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let (feed, active, seen) = (feed.clone(), Arc::clone(&active), Arc::clone(&seen));
                std::thread::spawn(move || {
                    let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
                    let request = lines.next().unwrap().unwrap();
                    while lines.next().is_some_and(|line| !line.unwrap().is_empty()) {}
                    let target = request.split(' ').nth(1).unwrap();
                    if target == "/feed" {
                        let _ = write!(
                            stream,
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{feed}",
                            feed.len()
                        );
                        return;
                    }
                    seen.fetch_max(active.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                    std::thread::sleep(delay);
                    active.fetch_sub(1, Ordering::SeqCst);
                    if target.starts_with("/cap?id=1&token=") {
                        let _ = write!(
                            stream,
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            MAX_DOC_BYTES + 1
                        );
                        return;
                    }
                    assert!(target.starts_with("/cap?id=") && target.ends_with("&token=s3cret"));
                    let doc = flood_document();
                    let _ = write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n",
                        doc.len()
                    );
                    let _ = stream.write_all(&doc);
                    let _ = stream.write_all(b"\r\n0\r\n\r\n");
                });
            }
        });
        (format!("{origin}/feed"), peak)
    }

    /// Links with a query string are fetched a chunk at once, so a poll
    /// waits for the slowest of each chunk, not for every link in turn; one
    /// over the document cap fails alone (#1613).
    #[test]
    fn query_bearing_links_are_fetched_a_chunk_at_once() {
        let delay = Duration::from_millis(400);
        let links = FETCH_CHUNK * 2;
        let (url, peak) = slow_query_feed(links, delay);
        let source = Source::build("feed", None, Some(&url), &[]).unwrap();
        let start = Instant::now();
        let load = source.load_at(chrono::Utc::now()).unwrap();
        let took = start.elapsed();
        assert_eq!(load.failed_documents, 1, "the oversized one");
        assert_eq!(load.alerts.len(), links - 1);
        let peak = peak.load(Ordering::SeqCst);
        assert!((2..=FETCH_CHUNK).contains(&peak), "{peak} at once");
        assert!(
            took < delay * u32::try_from(links / 2).unwrap(),
            "{took:?} for {links} links of {delay:?} each"
        );
    }

    /// Past the poll's time for them no chunk of query-bearing links is
    /// started; each is a failed document, which keeps its last good copy.
    #[test]
    fn query_bearing_links_past_the_budget_are_not_fetched() {
        let (url, peak) = slow_query_feed(1, Duration::ZERO);
        let (store, _) = build_http_store(&url).unwrap();
        let link = |id: usize| QueryLink {
            url: format!("https://feed.example/cap?id={id}"),
            request: DocumentRequest {
                path: ObjectPath::from("cap"),
                query: Some(format!("id={id}&token=s3cret")),
            },
        };
        let links: Vec<_> = (0..FETCH_CHUNK + 1).map(link).collect();
        let documents = fetch_query_links(&store, &links, Instant::now());
        assert_eq!(peak.load(Ordering::SeqCst), 0);
        assert_eq!(documents.len(), links.len());
        assert!(documents.iter().all(|(_, parsed)| parsed.is_none()));
        assert_eq!(documents[0].0, links[0].url);
    }
}
