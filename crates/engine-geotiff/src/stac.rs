//! STAC API client for discovering GeoTIFF assets.
//!
//! Fetches items from a STAC API endpoint, extracting timestamps and asset URLs.
//! Asset URLs are validated against an allowlist for SSRF protection.

use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, NaiveDate, Utc};
use ds_core::error::DataServerError;
use ds_core::redact::{self, SourceUrl};
use url::Url;

use crate::reader;

/// Maximum items per page when querying the STAC API.
pub(crate) const STAC_PAGE_LIMIT: u32 = 100;

/// Maximum number of pages to follow when paginating.
/// With 100 items/page, this allows up to 100K items on initial bootstrap.
/// Subsequent incremental polls typically need only 1-2 pages.
const STAC_MAX_PAGES: u32 = 1000;

/// HTTP request timeout for individual STAC API calls.
const STAC_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Total timeout budget for the entire pagination loop.
/// Generous for initial bootstrap; incremental polls finish quickly.
const STAC_TOTAL_TIMEOUT: Duration = Duration::from_secs(600);

/// How long a request's listing waits for its first page, before the
/// request's deadline stops it, for the host to count as stalled
/// ([`HostAnswer::Stalled`]). A request that queued for most of its deadline
/// leaves a page less, which says nothing of the host.
const STAC_STALLED_PAGE: Duration = Duration::from_secs(10);

/// The most bytes one STAC collection document or `/items` page may hold.
/// A page of [`STAC_PAGE_LIMIT`] items takes a few KiB per item, so this
/// leaves room for items with many assets and links while keeping what one
/// page holds in memory before it parses proportional to a page. A longer
/// body is an invalid answer, as one that does not parse is.
pub(crate) const STAC_MAX_PAGE_BYTES: usize = 16 * 1024 * 1024;

/// The caps on the bodies a [`StacClient`] reads, on the bytes read
/// whatever the answer states of its length.
#[derive(Debug, Clone, Copy)]
pub(crate) struct BodyLimits {
    /// A whole asset download ([`StacClient::get_asset_async`]).
    pub(crate) asset_bytes: u64,
    /// A collection document or an `/items` page.
    pub(crate) page_bytes: usize,
}

impl Default for BodyLimits {
    fn default() -> Self {
        Self {
            asset_bytes: crate::catalog::MAX_REMOTE_FILE_SIZE,
            page_bytes: STAC_MAX_PAGE_BYTES,
        }
    }
}

/// A single item discovered from a STAC catalog.
#[derive(Debug, Clone)]
pub struct StacItem {
    pub datetime: DateTime<Utc>,
    pub asset_url: SourceUrl,
    pub file_size: Option<u64>,
    pub item_id: String,
    pub bbox: Option<[f64; 4]>,
}

/// The caps that end a listing with pages still left.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ListingLimits {
    pub(crate) max_pages: u32,
    pub(crate) total_timeout: Duration,
    /// [`STAC_STALLED_PAGE`].
    pub(crate) stalled_page: Duration,
}

impl Default for ListingLimits {
    fn default() -> Self {
        Self {
            max_pages: STAC_MAX_PAGES,
            total_timeout: STAC_TOTAL_TIMEOUT,
            stalled_page: STAC_STALLED_PAGE,
        }
    }
}

/// How far a listing has read: where it starts, or where a request's
/// deadline stopped it ([`StacListing::Paused`]) and a later request goes on
/// (#1418). The page and time caps count over all of its requests.
pub struct ListingProgress {
    /// The items read so far, in the host's order.
    items: Vec<StacItem>,
    /// The page to read next.
    next: Url,
    /// The pages read so far.
    pages: u32,
    /// The time spent listing so far, not counting the time between requests.
    spent: Duration,
}

/// The next page without the token its URL may carry (#1609).
impl std::fmt::Debug for ListingProgress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ListingProgress")
            .field("items", &self.items.len())
            .field("next", &redact::url(self.next.as_str()))
            .field("pages", &self.pages)
            .field("spent", &self.spent)
            .finish()
    }
}

impl ListingProgress {
    /// The items read so far.
    pub(crate) fn items(&self) -> &[StacItem] {
        &self.items
    }

    #[cfg(test)]
    pub(crate) fn for_test(items: usize) -> Self {
        let item = StacItem {
            datetime: DateTime::UNIX_EPOCH,
            asset_url: SourceUrl::default(),
            file_size: None,
            item_id: String::new(),
            bbox: None,
        };
        Self {
            items: vec![item; items],
            next: Url::parse("http://localhost/items").unwrap(),
            pages: 0,
            spent: Duration::ZERO,
        }
    }
}

/// What a listing its request's deadline stopped learned of the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostAnswer {
    /// It answered at least one page of this request.
    Answered,
    /// It answered none, and the first was waited for `STAC_STALLED_PAGE`
    /// or longer.
    Stalled,
    /// It answered none in the little time the request had left.
    Unknown,
}

/// How a [`StacClient::fetch_items_until`] listing ended.
#[derive(Debug)]
pub enum StacListing {
    /// Every page was read, or the caller's `max_items` was reached: the
    /// items, sorted by datetime.
    Complete(Vec<StacItem>),
    /// The caller had seen enough with pages still left. What it saw is not
    /// the whole answer, so no items are returned.
    Stopped,
    /// `STAC_MAX_PAGES` or `STAC_TOTAL_TIMEOUT` ended the listing with pages
    /// still left (#1400): the items read so far, sorted by datetime. They
    /// are not the whole answer, so a caller must not take them for it. Only
    /// a poll installs them, because its next listing starts after the
    /// newest of them.
    Cut(Vec<StacItem>),
    /// The host refused a page with a 4xx other than 408 or 429. That says
    /// something about the request, not about the host's health, so a
    /// request path counts no circuit-breaker failure for it: a client
    /// shapes the window. No items are returned.
    Refused,
    /// The instant given to [`StacClient::list_within`] came with pages
    /// still left. A page in flight then is dropped, for the listing that
    /// goes on from the progress to ask for again.
    Paused(ListingProgress, HostAnswer),
}

/// The error of a listing the host refused ([`StacListing::Refused`]): the
/// opaque failure every API answers it with, as before.
pub(crate) fn listing_refused() -> DataServerError {
    DataServerError::Engine("STAC metadata request failed".into())
}

/// The `datetime` parameter of a listing over `start..=end`, or `None` for
/// no filter. RFC 3339 writes years 0000 to 9999 only. An end past that
/// range on its open side is written `..`, the STAC API's open end. The
/// sentinels EDR parses an open `..` end into, `DateTime::<Utc>::MIN_UTC`
/// and `MAX_UTC`, are such ends. Written out, they are dates the host
/// refuses. An end past the range on the other side is clamped into it:
/// the window holds no item either way.
fn datetime_param(start: DateTime<Utc>, end: DateTime<Utc>) -> Option<String> {
    let first = NaiveDate::from_ymd_opt(0, 1, 1)
        .and_then(|day| day.and_hms_opt(0, 0, 0))
        .expect("a valid date")
        .and_utc();
    let last = NaiveDate::from_ymd_opt(9999, 12, 31)
        .and_then(|day| day.and_hms_opt(23, 59, 59))
        .expect("a valid date")
        .and_utc();
    let write = |t: DateTime<Utc>| {
        t.clamp(first, last)
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string()
    };
    let start = (start >= first).then(|| write(start));
    let end = (end <= last).then(|| write(end));
    if start.is_none() && end.is_none() {
        return None;
    }
    let open = "..";
    Some(format!(
        "{}/{}",
        start.as_deref().unwrap_or(open),
        end.as_deref().unwrap_or(open)
    ))
}

/// What a HEAD of a STAC asset answered ([`StacClient::head_asset_async`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssetHead {
    /// The size its `Content-Length` states. 0 when it states none, or when
    /// the HEAD answered a client error other than 404 or a 501 (a URL
    /// signed for GET only answers HEAD with 403): the loader then downloads
    /// the asset whole.
    Size(u64),
    /// 404: the asset is gone (#1119).
    NotFound,
}

/// Extent metadata from a STAC collection (no item fetching needed).
#[derive(Debug, Clone)]
pub struct StacExtent {
    pub spatial_bbox: Option<[f64; 4]>,
    pub temporal_start: Option<DateTime<Utc>>,
    pub temporal_end: Option<DateTime<Utc>>,
}

/// Client for querying a STAC API items endpoint.
///
/// Uses an async reqwest::Client internally, bridged to sync via `block_in_place`.
/// This avoids the "cannot drop runtime in async context" panic that occurs with
/// `reqwest::blocking::Client` when used inside a tokio runtime.
pub struct StacClient {
    items_url: Url,
    /// Collection URL (items_url with `/items` stripped).
    collection_url: Url,
    asset_key: String,
    asset_allowlist: Vec<Url>,
    http: Arc<reqwest::Client>,
    limits: ListingLimits,
    body_limits: BodyLimits,
}

/// The endpoint and allowlist without the credentials or tokens their URLs
/// may carry (#1609).
impl std::fmt::Debug for StacClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let allowed: Vec<_> = self
            .asset_allowlist
            .iter()
            .map(|entry| redact::url(entry.as_str()))
            .collect();
        f.debug_struct("StacClient")
            .field("items_url", &redact::url(self.items_url.as_str()))
            .field("asset_key", &self.asset_key)
            .field("asset_allowlist", &allowed)
            .finish_non_exhaustive()
    }
}

impl StacClient {
    /// Create a new STAC client.
    ///
    /// `items_url` must be a valid URL pointing to a STAC items endpoint.
    /// `asset_allowlist` is a list of URL prefixes that asset URLs must match.
    pub fn new(
        items_url: &str,
        asset_key: &str,
        asset_allowlist: Vec<SourceUrl>,
    ) -> Result<Self, DataServerError> {
        let parsed_url = Url::parse(items_url).map_err(|e| {
            DataServerError::Engine(format!(
                "Invalid STAC URL '{}': {}",
                redact::url(items_url),
                e
            ))
        })?;

        if parsed_url.scheme() != "https" && parsed_url.scheme() != "http" {
            return Err(DataServerError::Engine(format!(
                "STAC URL must use http or https scheme, got '{}'",
                parsed_url.scheme()
            )));
        }

        let http = reqwest::Client::builder()
            .timeout(STAC_REQUEST_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .user_agent("MeteoCore/0.1")
            .build()
            .map_err(|e| {
                DataServerError::Engine(format!(
                    "Failed to build HTTP client: {}",
                    redact::error_chain(&e)
                ))
            })?;

        // Validate allowlist entries are valid http/https URLs
        let mut parsed_allowlist = Vec::with_capacity(asset_allowlist.len());
        for entry in &asset_allowlist {
            let parsed = Url::parse(entry).map_err(|e| {
                DataServerError::Engine(format!(
                    "Invalid allowlist URL '{}': {}",
                    redact::url(entry),
                    e
                ))
            })?;
            if parsed.scheme() != "http" && parsed.scheme() != "https" {
                return Err(DataServerError::Engine(format!(
                    "Allowlist URL must use http or https scheme, got '{}' in '{}'",
                    parsed.scheme(),
                    redact::url(entry)
                )));
            }
            // As CAP's `feed_allowlist`: `https://host/data` would also
            // admit `https://host/data-staging/…`. A bare host's path is `/`.
            if !parsed.path().ends_with('/') {
                return Err(DataServerError::Engine(format!(
                    "'stac_asset_allowlist' entry '{}' must end with '/' (a path prefix) \
                     to avoid unintended prefix widening",
                    redact::url(entry)
                )));
            }
            parsed_allowlist.push(parsed);
        }

        // Derive collection URL by stripping /items suffix
        let items_str = parsed_url.as_str();
        let collection_str = items_str
            .strip_suffix("/items")
            .or_else(|| items_str.strip_suffix("/items/"))
            .unwrap_or(items_str);
        let collection_url = Url::parse(collection_str).map_err(|e| {
            DataServerError::Engine(format!("Failed to derive collection URL: {}", e))
        })?;

        Ok(StacClient {
            items_url: parsed_url,
            collection_url,
            asset_key: asset_key.to_string(),
            asset_allowlist: parsed_allowlist,
            http: Arc::new(http),
            limits: ListingLimits::default(),
            body_limits: BodyLimits::default(),
        })
    }

    /// Replace the listing caps, so a test can reach them without a thousand
    /// pages or ten minutes.
    #[cfg(test)]
    pub(crate) fn set_listing_limits(&mut self, limits: ListingLimits) {
        self.limits = limits;
    }

    /// Replace the body caps, so a test can reach them with small bodies.
    #[cfg(test)]
    pub(crate) fn set_body_limits(&mut self, limits: BodyLimits) {
        self.body_limits = limits;
    }

    /// The most bytes a whole asset download reads
    /// ([`get_asset_async`](Self::get_asset_async)): an asset that states
    /// more is not fetched at all.
    pub fn max_asset_bytes(&self) -> u64 {
        self.body_limits.asset_bytes
    }

    /// Get a clone of the Arc-wrapped HTTP client for use in DataSource::HttpDirect.
    pub fn http_client(&self) -> Arc<reqwest::Client> {
        self.http.clone()
    }

    /// Bridge async to sync. Uses `block_in_place` when inside a tokio runtime,
    /// or creates a temporary runtime otherwise. Same pattern as DataStore.
    pub(crate) fn block_on<F, T>(&self, future: F) -> Result<T, DataServerError>
    where
        F: std::future::Future<Output = Result<T, DataServerError>>,
    {
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => tokio::task::block_in_place(|| handle.block_on(future)),
            Err(_) => {
                let rt = tokio::runtime::Runtime::new().map_err(|e| {
                    DataServerError::Engine(format!("Failed to create runtime: {}", e))
                })?;
                rt.block_on(future)
            }
        }
    }

    /// Fetch the collection extent from the STAC collection endpoint.
    ///
    /// Returns spatial bbox and temporal interval without fetching any items.
    /// This is used at startup to seed the catalog with extent information.
    pub fn fetch_extent(&self) -> Result<StacExtent, DataServerError> {
        let url = self.collection_url.as_str().to_string();
        let shown = redact::url(&url);
        tracing::debug!("STAC collection fetch: {shown}");
        let http = self.http.clone();
        let page_bytes = self.body_limits.page_bytes;
        let body: serde_json::Value = self.block_on(async {
            let response = http.get(&url).send().await.map_err(|e| {
                tracing::warn!(
                    "STAC collection request to {} failed: {}",
                    shown,
                    redact::error_chain(&e.without_url())
                );
                DataServerError::Engine("STAC collection request failed".into())
            })?;

            if !response.status().is_success() {
                tracing::warn!(
                    "STAC collection {} returned HTTP {}",
                    shown,
                    response.status()
                );
                return Err(DataServerError::Engine(
                    "STAC collection request failed".into(),
                ));
            }

            read_json(response, page_bytes).await.map_err(|e| {
                tracing::warn!("STAC collection response from {} invalid: {}", shown, e);
                DataServerError::Engine("STAC collection response invalid".into())
            })
        })?;

        // Extract spatial bbox: extent.spatial.bbox[0] = [west, south, east, north]
        let spatial_bbox = body["extent"]["spatial"]["bbox"]
            .as_array()
            .and_then(|bboxes| bboxes.first())
            .and_then(|bbox| bbox.as_array())
            .and_then(|arr| {
                if arr.len() >= 4 {
                    Some([
                        arr[0].as_f64()?,
                        arr[1].as_f64()?,
                        arr[2].as_f64()?,
                        arr[3].as_f64()?,
                    ])
                } else {
                    None
                }
            });

        // Extract temporal interval: extent.temporal.interval[0] = [start, end|null]
        let interval = body["extent"]["temporal"]["interval"]
            .as_array()
            .and_then(|intervals| intervals.first())
            .and_then(|i| i.as_array());

        let temporal_start = interval
            .and_then(|arr| arr.first())
            .and_then(|v| v.as_str())
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.with_timezone(&Utc));

        let temporal_end = interval
            .and_then(|arr| arr.get(1))
            .and_then(|v| v.as_str()) // null means ongoing
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.with_timezone(&Utc));

        Ok(StacExtent {
            spatial_bbox,
            temporal_start,
            temporal_end,
        })
    }

    /// Fetch items from the STAC API, optionally filtered by time range.
    ///
    /// Returns items sorted by datetime (ascending). Follows pagination up to
    /// `STAC_MAX_PAGES` pages. Stops early if `max_items` is reached.
    ///
    /// A listing a cap cuts returns the items read so far like a complete
    /// one ([`StacListing::Cut`]), so this is for a poll, whose next listing
    /// starts after the newest of them. A request path takes
    /// [`fetch_items_until`](Self::fetch_items_until) and tells them apart:
    /// nothing lists a window again once it holds an item (#1400).
    pub fn fetch_items(
        &self,
        time_filter: Option<(DateTime<Utc>, DateTime<Utc>)>,
        max_items: Option<usize>,
    ) -> Result<Vec<StacItem>, DataServerError> {
        match self.fetch_items_until(time_filter, max_items, |_| false)? {
            StacListing::Complete(items) | StacListing::Cut(items) => Ok(items),
            StacListing::Refused => Err(listing_refused()),
            StacListing::Stopped | StacListing::Paused(..) => {
                unreachable!("a listing with no end of its own is not stopped")
            }
        }
    }

    /// [`fetch_items`](Self::fetch_items) that stops paging once the caller
    /// has seen enough (#1075). `enough` is called with each page's parsed
    /// items; when it returns `true` and another page is left, the listing
    /// ends there as [`StacListing::Stopped`], without following the `next`
    /// link. On the last page the listing is complete whatever it returns.
    /// Another page left past `STAC_MAX_PAGES` or `STAC_TOTAL_TIMEOUT` ends
    /// it as [`StacListing::Cut`] (#1400). A page the host refuses with a
    /// 4xx other than 408 or 429 ends it as [`StacListing::Refused`].
    ///
    /// For a render, whose listing does not start once its
    /// `ds_core::deadline` has passed (#18, `DeadlineExceeded`) and otherwise
    /// pages to its end within the limits above, so the render installs it
    /// for the retry, and for a poll, which has no deadline. An EDR query,
    /// which holds a query slot while it lists, takes
    /// [`list_within`](Self::list_within).
    pub fn fetch_items_until(
        &self,
        time_filter: Option<(DateTime<Utc>, DateTime<Utc>)>,
        max_items: Option<usize>,
        enough: impl FnMut(&[StacItem]) -> bool,
    ) -> Result<StacListing, DataServerError> {
        let start = self.start_listing(time_filter, max_items);
        self.list_within(start, max_items, None, enough)
    }

    /// A listing over `time_filter` with nothing read yet, for
    /// [`list_within`](Self::list_within).
    pub fn start_listing(
        &self,
        time_filter: Option<(DateTime<Utc>, DateTime<Utc>)>,
        max_items: Option<usize>,
    ) -> ListingProgress {
        ListingProgress {
            items: Vec::new(),
            next: self.build_initial_url(time_filter, max_items),
            pages: 0,
            spent: Duration::ZERO,
        }
    }

    /// Go on with a listing until `stop`, the request's deadline: with a page
    /// left then it is [`StacListing::Paused`], whose progress a later
    /// request passes back in (#1418). Otherwise as
    /// [`fetch_items_until`](Self::fetch_items_until), with the limits
    /// counted over all of the listing's requests. `enough` is not called
    /// for the items `progress` holds already.
    pub fn list_within(
        &self,
        progress: ListingProgress,
        max_items: Option<usize>,
        stop: Option<Instant>,
        mut enough: impl FnMut(&[StacItem]) -> bool,
    ) -> Result<StacListing, DataServerError> {
        let ListingProgress {
            mut items,
            next: mut url,
            mut pages,
            spent,
        } = progress;
        let pages_before = pages;
        let start_time = Instant::now();
        ds_core::deadline::check()?;

        // Both caps are checked only with a `next` link followed, or on the
        // first page: the listing they end has a page left.
        loop {
            if pages >= self.limits.max_pages {
                tracing::warn!("STAC pagination limit reached ({pages} pages), stopping");
                items.sort_by_key(|item| item.datetime);
                return Ok(StacListing::Cut(items));
            }

            if spent + start_time.elapsed() > self.limits.total_timeout {
                tracing::warn!(
                    "STAC total timeout reached ({:?}), stopping after {} pages",
                    self.limits.total_timeout,
                    pages
                );
                items.sort_by_key(|item| item.datetime);
                return Ok(StacListing::Cut(items));
            }

            let url_str = url.as_str().to_string();
            let shown = redact::url(&url_str);
            tracing::debug!("STAC fetch: {shown}");
            let http = self.http.clone();
            let page_bytes = self.body_limits.page_bytes;
            let page = async {
                let retry_delays = [
                    Duration::from_millis(100),
                    Duration::from_millis(200),
                    Duration::from_millis(400),
                ];
                let max_attempts = retry_delays.len() + 1; // 1 initial + 3 retries

                let mut last_err = None;
                for attempt in 0..max_attempts {
                    let result = http.get(&url_str).send().await;
                    match result {
                        Ok(response) => {
                            let status = response.status();
                            if status.is_success() {
                                return read_json(response, page_bytes).await.map(Some).map_err(
                                    |e| {
                                        tracing::warn!(
                                            "STAC response from {} is invalid: {}",
                                            shown,
                                            e
                                        );
                                        DataServerError::Engine("STAC response invalid".into())
                                    },
                                );
                            }
                            // 4xx: do not retry (client error)
                            if status.is_client_error() {
                                tracing::warn!(
                                    "STAC API {} returned HTTP {} (not retrying)",
                                    shown,
                                    status
                                );
                                // A timeout or throttle is the host's state.
                                if matches!(
                                    status,
                                    reqwest::StatusCode::REQUEST_TIMEOUT
                                        | reqwest::StatusCode::TOO_MANY_REQUESTS
                                ) {
                                    return Err(DataServerError::Engine(
                                        "STAC metadata request failed".into(),
                                    ));
                                }
                                return Ok(None);
                            }
                            // 5xx: retry
                            tracing::warn!(
                                "STAC API {} returned HTTP {} (attempt {}/{})",
                                shown,
                                status,
                                attempt + 1,
                                max_attempts
                            );
                            last_err = Some(DataServerError::Engine(
                                "STAC metadata request failed".into(),
                            ));
                        }
                        Err(e) => {
                            tracing::warn!(
                                "STAC request to {} failed: {} (attempt {}/{})",
                                shown,
                                redact::error_chain(&e.without_url()),
                                attempt + 1,
                                max_attempts
                            );
                            last_err = Some(DataServerError::Engine(
                                "STAC metadata request failed".into(),
                            ));
                        }
                    }

                    // Sleep before retry (not after last attempt)
                    if attempt < retry_delays.len() {
                        tokio::time::sleep(retry_delays[attempt]).await;
                    }
                }

                Err(last_err.unwrap_or_else(|| {
                    DataServerError::Engine("STAC metadata request failed".into())
                }))
            };
            // The outer `None`: `stop` came before the page's answer.
            let answer: Option<Option<serde_json::Value>> = self.block_on(async {
                match stop {
                    None => page.await.map(Some),
                    Some(stop) => match tokio::time::timeout_at(stop.into(), page).await {
                        Ok(body) => body.map(Some),
                        Err(_) => Ok(None),
                    },
                }
            })?;
            let body = match answer {
                Some(Some(body)) => body,
                Some(None) => return Ok(StacListing::Refused),
                None => {
                    let host = if pages > pages_before {
                        HostAnswer::Answered
                    } else if start_time.elapsed() >= self.limits.stalled_page {
                        HostAnswer::Stalled
                    } else {
                        HostAnswer::Unknown
                    };
                    let progress = ListingProgress {
                        items,
                        next: url,
                        pages,
                        spent: spent + start_time.elapsed(),
                    };
                    return Ok(StacListing::Paused(progress, host));
                }
            };

            // Parse features array
            let features = body["features"].as_array().ok_or_else(|| {
                DataServerError::Engine("STAC response missing 'features' array".to_string())
            })?;

            if features.is_empty() {
                break;
            }

            let page_start = items.len();
            for feature in features {
                if let Some(item) = self.parse_item(feature) {
                    items.push(item);
                }
            }

            // Check if we have enough items
            if let Some(max) = max_items {
                if items.len() >= max {
                    items.truncate(max);
                    break;
                }
            }

            // Follow pagination
            let next = self.extract_next_link(&body);
            let seen_enough = enough(&items[page_start..]);
            match next {
                Some(_) if seen_enough => return Ok(StacListing::Stopped),
                Some(next_url) => {
                    url = next_url;
                    pages += 1;
                }
                None => break,
            }
        }

        // Sort by datetime ascending
        items.sort_by_key(|item| item.datetime);

        Ok(StacListing::Complete(items))
    }

    /// Build the initial request URL with query parameters.
    fn build_initial_url(
        &self,
        time_filter: Option<(DateTime<Utc>, DateTime<Utc>)>,
        max_items: Option<usize>,
    ) -> Url {
        let mut url = self.items_url.clone();

        let limit = max_items
            .map(|m| (m as u32).min(STAC_PAGE_LIMIT))
            .unwrap_or(STAC_PAGE_LIMIT);

        url.query_pairs_mut()
            .append_pair("limit", &limit.to_string());

        if let Some(datetime) = time_filter.and_then(|(start, end)| datetime_param(start, end)) {
            url.query_pairs_mut().append_pair("datetime", &datetime);
        }

        url
    }

    /// Parse a single GeoJSON feature into a StacItem.
    /// Returns None if the feature is missing required fields or the asset URL
    /// is not in the allowlist.
    fn parse_item(&self, feature: &serde_json::Value) -> Option<StacItem> {
        let item_id = feature["id"].as_str().unwrap_or("unknown").to_string();

        // Extract datetime from properties (fall back to start_datetime per STAC spec)
        let datetime_str = feature["properties"]["datetime"]
            .as_str()
            .or_else(|| feature["properties"]["start_datetime"].as_str());
        let datetime_str = match datetime_str {
            Some(s) => s,
            None => {
                tracing::warn!("STAC item '{}' has no datetime, skipping", item_id);
                return None;
            }
        };
        let datetime = DateTime::parse_from_rfc3339(datetime_str)
            .ok()
            .or_else(|| {
                // Try without timezone (assume UTC)
                chrono::NaiveDateTime::parse_from_str(datetime_str, "%Y-%m-%dT%H:%M:%SZ")
                    .ok()
                    .map(|dt| dt.and_utc().fixed_offset())
            })?
            .with_timezone(&Utc);

        // Extract asset URL
        let asset = &feature["assets"][&self.asset_key];
        let asset_url = asset["href"].as_str()?;

        // Validate asset URL scheme (reject file://, data:, gopher://, etc.)
        if !asset_url.starts_with("http://") && !asset_url.starts_with("https://") {
            tracing::warn!(
                "STAC item '{}': asset URL has invalid scheme, skipping",
                item_id,
            );
            return None;
        }

        // SSRF protection: validate asset URL against allowlist
        if !self.is_url_allowed(asset_url) {
            tracing::warn!(
                "STAC item '{}': asset URL not in allowlist, skipping",
                item_id,
            );
            return None;
        }

        let file_size = asset["file:size"]
            .as_u64()
            .or_else(|| asset["content-length"].as_u64());

        // Extract bbox from top-level feature (standard STAC: [west, south, east, north])
        let bbox = feature["bbox"].as_array().and_then(|arr| {
            if arr.len() >= 4 {
                Some([
                    arr[0].as_f64()?,
                    arr[1].as_f64()?,
                    arr[2].as_f64()?,
                    arr[3].as_f64()?,
                ])
            } else {
                None
            }
        });

        Some(StacItem {
            datetime,
            asset_url: asset_url.into(),
            file_size,
            item_id,
            bbox,
        })
    }

    /// Extract the "next" pagination link from a STAC response.
    /// Validates that the next URL is same-origin to prevent redirect attacks.
    fn extract_next_link(&self, body: &serde_json::Value) -> Option<Url> {
        let links = body["links"].as_array()?;

        for link in links {
            if link["rel"].as_str() == Some("next") {
                let href = link["href"].as_str()?;
                let next_url = Url::parse(href).ok()?;

                if !self.is_same_origin(&next_url) {
                    tracing::warn!(
                        "STAC pagination: next link '{}' is cross-origin, stopping",
                        redact::url(href)
                    );
                    return None;
                }

                return Some(next_url);
            }
        }

        None
    }

    /// Check if a URL matches any entry in the asset allowlist.
    /// Compares scheme, host, and port exactly, then checks that the asset path
    /// starts with the allowlist entry's path. This prevents hostname confusion
    /// (e.g., allowlist "example.com" matching "example.comevil").
    ///
    /// Path handling: every entry's path ends in "/" ([`Self::new`] refuses others), so a
    /// prefix never admits a sibling path. An entry without a path (e.g.,
    /// "https://host.com") has the path "/" and matches all paths on that host.
    fn is_url_allowed(&self, url: &str) -> bool {
        let parsed = match Url::parse(url) {
            Ok(u) => u,
            Err(_) => return false,
        };

        self.asset_allowlist.iter().any(|allowed| {
            parsed.scheme() == allowed.scheme()
                && parsed.host() == allowed.host()
                && parsed.port() == allowed.port()
                && parsed.path().starts_with(allowed.path())
        })
    }

    /// Check if a URL has the same scheme+host as the items URL.
    fn is_same_origin(&self, url: &Url) -> bool {
        url.scheme() == self.items_url.scheme()
            && url.host() == self.items_url.host()
            && url.port() == self.items_url.port()
    }

    // --- Direct HTTP methods for asset fetching ---
    // These bypass object_store which URL-encodes path components
    // (breaking Ceph RGW URLs with colons in the path).

    /// Fetch the file size via a HEAD request.
    pub fn head_asset(&self, url: &str) -> Result<AssetHead, DataServerError> {
        self.block_on(self.head_asset_async(url))
    }

    /// Async [`head_asset`](Self::head_asset), for callers already on a
    /// runtime (the poll-cycle metadata preload, #90). A HEAD that gets no
    /// answer, a server error or a 429 is an `Err`: a full download would go
    /// to the same failing host (#1025). A 429, 502, 503 or 504 is
    /// `Unavailable`, as a store that kept answering so is
    /// ([`reader::http_status_error`], #1523). 501 Not Implemented is no
    /// failure: the origin does not serve HEAD.
    pub async fn head_asset_async(&self, url: &str) -> Result<AssetHead, DataServerError> {
        let resp = self.http.head(url).send().await.map_err(|e| {
            tracing::warn!(
                "HEAD failed for '{}': {}",
                redact::url(url),
                redact::error_chain(&e.without_url())
            );
            DataServerError::Engine("Failed to fetch remote file metadata".into())
        })?;
        let status = resp.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(AssetHead::NotFound);
        }
        if ds_storage::is_unavailable_status(status.as_u16())
            || (status.is_server_error() && status != reqwest::StatusCode::NOT_IMPLEMENTED)
        {
            tracing::warn!("HEAD returned {} for '{}'", status, redact::url(url));
            return Err(reader::http_status_error("STAC asset HEAD", status));
        }
        if !status.is_success() {
            tracing::warn!("HEAD returned {} for '{}'", status, redact::url(url));
            return Ok(AssetHead::Size(0));
        }
        let size = resp
            .headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        Ok(AssetHead::Size(size))
    }

    /// Download an entire asset.
    pub fn get_asset(&self, url: &str) -> Result<bytes::Bytes, DataServerError> {
        self.block_on(self.get_asset_async(url))
    }

    /// Async [`get_asset`](Self::get_asset), for callers already on a runtime
    /// (the poll-cycle metadata preload, #90). A 429, 502, 503 or 504 is
    /// `Unavailable`, which every API answers 503 `SourceUnavailable`
    /// ([`reader::http_status_error`], #1523).
    ///
    /// Reads at most [`max_asset_bytes`](Self::max_asset_bytes): an answer
    /// whose `Content-Length` states more is refused before its body is read,
    /// and a body that runs past the cap, stated or not, is refused as soon
    /// as it does. The item's `file:size` and a HEAD only decide whether to
    /// start the download; they do not bound it.
    pub async fn get_asset_async(&self, url: &str) -> Result<bytes::Bytes, DataServerError> {
        let limit = self.body_limits.asset_bytes;
        let resp = self.http.get(url).send().await.map_err(|e| {
            tracing::warn!(
                "Download failed for '{}': {}",
                redact::url(url),
                redact::error_chain(&e.without_url())
            );
            DataServerError::Engine("Failed to download remote file".into())
        })?;
        if !resp.status().is_success() {
            tracing::warn!(
                "Download returned {} for '{}'",
                resp.status(),
                redact::url(url)
            );
            return Err(reader::http_status_error(
                "STAC asset download",
                resp.status(),
            ));
        }
        let within = usize::try_from(limit).unwrap_or(usize::MAX);
        match reader::read_body_within(resp, within).await {
            Ok(Some(data)) => Ok(data),
            Ok(None) => {
                tracing::warn!(
                    "STAC asset '{}' holds more than {} bytes, not downloading it",
                    redact::url(url),
                    limit
                );
                Err(DataServerError::Engine(format!(
                    "File too large (over {limit} bytes max)"
                )))
            }
            Err(e) => {
                tracing::warn!(
                    "Failed to read download body from '{}': {}",
                    redact::url(url),
                    redact::error_chain(&e)
                );
                Err(DataServerError::Engine(
                    "Failed to download remote file".into(),
                ))
            }
        }
    }
}

/// The JSON document of a STAC answer of at most `limit` bytes, read with
/// that cap whatever its `Content-Length` states
/// ([`reader::read_body_within`]). A longer, unreadable or invalid body is
/// an `Err` with the detail for the caller to log.
async fn read_json(resp: reqwest::Response, limit: usize) -> Result<serde_json::Value, String> {
    let body = reader::read_body_within(resp, limit)
        .await
        .map_err(|e| format!("body: {}", redact::error_chain(&e)))?
        .ok_or_else(|| format!("holds more than {limit} bytes"))?;
    serde_json::from_slice(&body).map_err(|e| format!("not valid JSON: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_stac_item() {
        let client = StacClient::new(
            "https://api.example.com/collections/radar/items",
            "data",
            vec!["https://thredds.example.com/".into()],
        )
        .unwrap();

        let feature = serde_json::json!({
            "id": "radar-20260325T1200Z",
            "type": "Feature",
            "properties": {
                "datetime": "2026-03-25T12:00:00Z"
            },
            "assets": {
                "data": {
                    "href": "https://thredds.example.com/radar/20260325T1200Z.tif",
                    "file:size": 1048576
                }
            }
        });

        let item = client.parse_item(&feature).unwrap();
        assert_eq!(item.item_id, "radar-20260325T1200Z");
        assert_eq!(item.datetime.to_rfc3339(), "2026-03-25T12:00:00+00:00");
        assert_eq!(
            item.asset_url,
            "https://thredds.example.com/radar/20260325T1200Z.tif"
        );
        assert_eq!(item.file_size, Some(1048576));
    }

    /// The client, its items and their catalog entries print no signature or
    /// credentials of their URLs (#1609).
    #[test]
    fn debug_output_has_no_url_secrets() {
        let client = StacClient::new(
            "https://u:s3cret@stac.example.com/items?token=s3cret",
            "data",
            vec!["https://data.example.com/?sig=s3cret".into()],
        )
        .unwrap();
        let item = StacItem {
            datetime: DateTime::UNIX_EPOCH,
            asset_url: "https://data.example.com/a.tif?sig=s3cret".into(),
            file_size: None,
            item_id: "a".into(),
            bbox: None,
        };
        let entry = crate::catalog::FileEntry::stac_stub(
            item.asset_url.as_str().into(),
            0,
            crate::catalog::StacStub {
                bbox: None,
                asset_url: item.asset_url.clone(),
            },
        );
        let shown = format!("{client:?} {item:?} {entry:?}");
        assert!(shown.contains("https://data.example.com/a.tif"), "{shown}");
        assert!(!shown.contains("s3cret"), "{shown}");
    }

    #[test]
    fn ssrf_blocked() {
        let client = StacClient::new(
            "https://api.example.com/collections/radar/items",
            "data",
            vec!["https://thredds.example.com/".into()],
        )
        .unwrap();

        let feature = serde_json::json!({
            "id": "evil",
            "type": "Feature",
            "properties": {
                "datetime": "2026-03-25T12:00:00Z"
            },
            "assets": {
                "data": {
                    "href": "http://169.254.169.254/latest/meta-data/",
                    "file:size": 100
                }
            }
        });

        assert!(client.parse_item(&feature).is_none());
    }

    #[test]
    fn pagination_next_link() {
        let client = StacClient::new(
            "https://api.example.com/collections/radar/items",
            "data",
            vec![],
        )
        .unwrap();

        let body = serde_json::json!({
            "features": [],
            "links": [
                {
                    "rel": "next",
                    "href": "https://api.example.com/collections/radar/items?offset=100"
                }
            ]
        });

        let next = client.extract_next_link(&body).unwrap();
        assert_eq!(
            next.as_str(),
            "https://api.example.com/collections/radar/items?offset=100"
        );
    }

    #[test]
    fn pagination_cross_origin_blocked() {
        let client = StacClient::new(
            "https://api.example.com/collections/radar/items",
            "data",
            vec![],
        )
        .unwrap();

        let body = serde_json::json!({
            "features": [],
            "links": [
                {
                    "rel": "next",
                    "href": "https://evil.example.com/collections/radar/items?offset=100"
                }
            ]
        });

        assert!(client.extract_next_link(&body).is_none());
    }

    #[test]
    fn missing_datetime_skipped() {
        let client = StacClient::new(
            "https://api.example.com/collections/radar/items",
            "data",
            vec!["https://thredds.example.com/".into()],
        )
        .unwrap();

        let feature = serde_json::json!({
            "id": "no-datetime",
            "type": "Feature",
            "properties": {},
            "assets": {
                "data": {
                    "href": "https://thredds.example.com/radar/file.tif"
                }
            }
        });

        assert!(client.parse_item(&feature).is_none());
    }

    #[test]
    fn missing_asset_key_skipped() {
        let client = StacClient::new(
            "https://api.example.com/collections/radar/items",
            "data",
            vec!["https://thredds.example.com/".into()],
        )
        .unwrap();

        let feature = serde_json::json!({
            "id": "wrong-key",
            "type": "Feature",
            "properties": {
                "datetime": "2026-03-25T12:00:00Z"
            },
            "assets": {
                "thumbnail": {
                    "href": "https://thredds.example.com/radar/thumb.png"
                }
            }
        });

        assert!(client.parse_item(&feature).is_none());
    }

    #[test]
    fn build_url_with_time_filter() {
        let client = StacClient::new(
            "https://api.example.com/collections/radar/items",
            "data",
            vec![],
        )
        .unwrap();

        let start = "2026-03-25T10:00:00Z".parse::<DateTime<Utc>>().unwrap();
        let end = "2026-03-25T12:00:00Z".parse::<DateTime<Utc>>().unwrap();

        let url = client.build_initial_url(Some((start, end)), None);
        let query: String = url.query().unwrap_or("").to_string();
        assert!(query.contains("datetime=2026-03-25T10%3A00%3A00Z%2F2026-03-25T12%3A00%3A00Z"));
        assert!(query.contains("limit=100"));
        assert!(!query.contains("sortby")); // sortby removed — client-side sort only
    }

    /// RFC 3339 writes years 0000 to 9999 only. An end past that range on
    /// its open side, as the sentinels EDR parses `..` into are, is the
    /// STAC API's open end `..`; one past it on the other side is clamped
    /// into it, which keeps the window's items. Open at both ends is no
    /// filter.
    #[test]
    fn build_url_with_an_open_end() {
        let client = StacClient::new(
            "https://api.example.com/collections/radar/items",
            "data",
            vec![],
        )
        .unwrap();
        let datetime = |start, end| {
            let url = client.build_initial_url(Some((start, end)), None);
            url.query_pairs()
                .find(|(key, _)| key == "datetime")
                .map(|(_, value)| value.into_owned())
        };
        let t = "2026-03-25T10:00:00Z".parse::<DateTime<Utc>>().unwrap();
        let (min, max) = (DateTime::<Utc>::MIN_UTC, DateTime::<Utc>::MAX_UTC);
        let year = |y| {
            chrono::NaiveDate::from_ymd_opt(y, 6, 1)
                .unwrap()
                .and_hms_opt(0, 0, 0)
                .unwrap()
                .and_utc()
        };

        assert_eq!(datetime(min, t).as_deref(), Some("../2026-03-25T10:00:00Z"));
        assert_eq!(datetime(t, max).as_deref(), Some("2026-03-25T10:00:00Z/.."));
        assert_eq!(datetime(min, max), None);
        assert_eq!(
            datetime(year(-1), year(10_000)),
            None,
            "past the range on the open side"
        );
        assert_eq!(
            datetime(year(10_000), max).as_deref(),
            Some("9999-12-31T23:59:59Z/.."),
            "a window after the range holds no item"
        );
        assert_eq!(
            datetime(min, year(-1)).as_deref(),
            Some("../0000-01-01T00:00:00Z")
        );
        assert_eq!(
            datetime(year(0), year(9999)).as_deref(),
            Some("0000-06-01T00:00:00Z/9999-06-01T00:00:00Z")
        );
    }

    #[test]
    fn build_url_with_max_items() {
        let client = StacClient::new(
            "https://api.example.com/collections/radar/items",
            "data",
            vec![],
        )
        .unwrap();

        let url = client.build_initial_url(None, Some(10));
        let query: String = url.query().unwrap_or("").to_string();
        assert!(query.contains("limit=10"));
    }

    #[test]
    fn is_url_allowed_checks_prefix() {
        let client = StacClient::new(
            "https://api.example.com/items",
            "data",
            vec![
                "https://thredds.met.no/".into(),
                "https://cdn.example.com/data/".into(),
            ],
        )
        .unwrap();

        assert!(client.is_url_allowed("https://thredds.met.no/radar/file.tif"));
        assert!(client.is_url_allowed("https://cdn.example.com/data/file.tif"));
        assert!(!client.is_url_allowed("https://evil.com/file.tif"));
        assert!(!client.is_url_allowed("http://thredds.met.no/file.tif")); // wrong scheme
    }

    #[test]
    fn same_origin_check() {
        let client = StacClient::new(
            "https://api.example.com/collections/radar/items",
            "data",
            vec![],
        )
        .unwrap();

        let same = Url::parse("https://api.example.com/other/path").unwrap();
        assert!(client.is_same_origin(&same));

        let different_host = Url::parse("https://other.example.com/path").unwrap();
        assert!(!client.is_same_origin(&different_host));

        let different_scheme = Url::parse("http://api.example.com/path").unwrap();
        assert!(!client.is_same_origin(&different_scheme));
    }

    #[test]
    fn start_datetime_fallback() {
        let client = StacClient::new(
            "https://api.example.com/collections/radar/items",
            "data",
            vec!["https://thredds.example.com/".into()],
        )
        .unwrap();

        let feature = serde_json::json!({
            "id": "range-item",
            "type": "Feature",
            "properties": {
                "datetime": null,
                "start_datetime": "2026-03-25T12:00:00Z",
                "end_datetime": "2026-03-25T13:00:00Z"
            },
            "assets": {
                "data": {
                    "href": "https://thredds.example.com/radar/file.tif"
                }
            }
        });

        let item = client.parse_item(&feature).unwrap();
        assert_eq!(item.datetime.to_rfc3339(), "2026-03-25T12:00:00+00:00");
    }

    #[test]
    fn url_hostname_confusion_blocked() {
        let client = StacClient::new(
            "https://api.example.com/items",
            "data",
            vec!["https://example.com/".into()],
        )
        .unwrap();

        // "example.comevil" should NOT match "example.com"
        assert!(!client.is_url_allowed("https://example.comevil/file.tif"));
        // But "example.com/subpath" should match
        assert!(client.is_url_allowed("https://example.com/subpath/file.tif"));
    }

    #[test]
    fn invalid_scheme_blocked() {
        let client = StacClient::new(
            "https://api.example.com/collections/radar/items",
            "data",
            vec!["https://thredds.example.com/".into()],
        )
        .unwrap();

        let feature = serde_json::json!({
            "id": "file-scheme",
            "type": "Feature",
            "properties": {
                "datetime": "2026-03-25T12:00:00Z"
            },
            "assets": {
                "data": {
                    "href": "file:///etc/passwd"
                }
            }
        });

        assert!(client.parse_item(&feature).is_none());
    }

    #[test]
    fn invalid_allowlist_entry_rejected() {
        let result = StacClient::new(
            "https://api.example.com/items",
            "data",
            vec!["not-a-url".into()],
        );
        assert!(result.is_err());
    }

    /// An entry whose path does not end in `/` would also admit sibling
    /// paths that start with it (#1613); a bare host admits all its paths.
    #[test]
    fn an_allowlist_entry_must_be_a_path_prefix() {
        let client = |entry: &str| {
            StacClient::new("https://api.example.com/items", "data", vec![entry.into()])
        };
        let error = client("https://cdn.example.com/data?token=s3cret")
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("entry 'https://cdn.example.com/data' must end with '/'"),
            "{error}"
        );
        let data = client("https://cdn.example.com/data/").unwrap();
        assert!(data.is_url_allowed("https://cdn.example.com/data/a.tif"));
        assert!(!data.is_url_allowed("https://cdn.example.com/data-staging/a.tif"));
        let host = client("https://cdn.example.com").unwrap();
        assert!(host.is_url_allowed("https://cdn.example.com/data/a.tif"));
    }

    #[test]
    fn non_http_allowlist_entry_rejected() {
        let result = StacClient::new(
            "https://api.example.com/items",
            "data",
            vec!["ftp://files.example.com/".into()],
        );
        assert!(result.is_err());
    }

    #[test]
    fn parse_stac_item_with_bbox() {
        let client = StacClient::new(
            "https://api.example.com/collections/radar/items",
            "data",
            vec!["https://thredds.example.com/".into()],
        )
        .unwrap();

        let feature = serde_json::json!({
            "id": "radar-bbox",
            "type": "Feature",
            "bbox": [10.0, 55.0, 30.0, 72.0],
            "properties": {
                "datetime": "2026-03-25T12:00:00Z"
            },
            "assets": {
                "data": {
                    "href": "https://thredds.example.com/radar/file.tif",
                    "file:size": 2048
                }
            }
        });

        let item = client.parse_item(&feature).unwrap();
        let bbox = item.bbox.expect("bbox should be Some");
        assert_eq!(bbox, [10.0, 55.0, 30.0, 72.0]);
    }

    #[test]
    fn parse_stac_item_without_bbox() {
        let client = StacClient::new(
            "https://api.example.com/collections/radar/items",
            "data",
            vec!["https://thredds.example.com/".into()],
        )
        .unwrap();

        let feature = serde_json::json!({
            "id": "radar-no-bbox",
            "type": "Feature",
            "properties": {
                "datetime": "2026-03-25T12:00:00Z"
            },
            "assets": {
                "data": {
                    "href": "https://thredds.example.com/radar/file.tif"
                }
            }
        });

        let item = client.parse_item(&feature).unwrap();
        assert!(item.bbox.is_none());
    }

    #[test]
    fn redirect_policy_is_none() {
        // Verify client builds successfully with redirect disabled
        let client = StacClient::new(
            "https://api.example.com/items",
            "data",
            vec!["https://data.example.com/".into()],
        );
        assert!(client.is_ok());
    }
}
