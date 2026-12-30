use thiserror::Error;

/// Typed error hierarchy for storage operations.
///
/// Callers can match on specific variants to distinguish not-found from
/// timeout from permission-denied, rather than parsing error strings.
#[derive(Debug, Error)]
pub enum StorageError {
    #[error("Object not found: {0}")]
    NotFound(String),

    #[error("Storage request timed out: {0}")]
    Timeout(String),

    #[error("Permission denied: {0}")]
    PermissionDenied(String),

    /// The store kept refusing the request through all of object_store's
    /// retries, its last answer a 429, 502, 503 or 504 ([`unavailable`]):
    /// an upstream that throttles or is down for now (#1355). Or an Azure
    /// container whose SAS token could not be had or was refused (#1560).
    #[error("Storage unavailable: {0}")]
    Unavailable(String),

    #[error("Storage error: {0}")]
    Other(String),
}

/// An `Unavailable` store stays [`DataServerError::Unavailable`], with the
/// store's error as its detail, so the APIs answer it with their 503; every
/// other failure is a [`DataServerError::Storage`].
///
/// [`DataServerError::Unavailable`]: ds_core::error::DataServerError::Unavailable
/// [`DataServerError::Storage`]: ds_core::error::DataServerError::Storage
impl From<StorageError> for ds_core::error::DataServerError {
    fn from(err: StorageError) -> Self {
        match err {
            StorageError::Unavailable(detail) => {
                ds_core::error::DataServerError::Unavailable(detail)
            }
            err => ds_core::error::DataServerError::Storage(err.to_string()),
        }
    }
}

/// The refusal a failed range read stands for, if it is one no retry can
/// change (#1074). object_store types a 404 as `NotFound` on every store
/// and a 401/403 as `PermissionDenied`/`Unauthenticated` on the cloud
/// stores. Anything else, a 416 included and a 403 from its HTTP store,
/// arrives as `Generic`, with the status only in the text of its private
/// request error, which [`http_status`] reads.
pub(crate) fn range_refusal(err: &object_store::Error) -> Option<crate::RangeRefusal> {
    use crate::RangeRefusal;
    match err {
        object_store::Error::NotFound { .. } => Some(RangeRefusal::NotFound),
        object_store::Error::PermissionDenied { .. }
        | object_store::Error::Unauthenticated { .. } => Some(RangeRefusal::Forbidden),
        _ => match http_status(err)? {
            404 => Some(RangeRefusal::NotFound),
            401 | 403 => Some(RangeRefusal::Forbidden),
            416 => Some(RangeRefusal::Truncated),
            _ => None,
        },
    }
}

/// Whether the server refused to show a page for good: a redirect or a 4xx
/// other than a throttle's.
pub(crate) fn will_not_show(err: &object_store::Error) -> bool {
    range_refusal(err).is_some()
        || http_status(err).is_some_and(|status| (300..500).contains(&status) && status != 429)
}

/// The HTTP status in an object_store error's source chain, whose request
/// error reads "Server returned non-2xx status code: 416 Range Not
/// Satisfiable: …". That type is private, so this reads its text;
/// `range_tests` pins the format against a real HTTP server.
fn http_status(err: &(dyn std::error::Error + 'static)) -> Option<u16> {
    let mut next = Some(err);
    while let Some(err) = next {
        if let Some(rest) = err
            .to_string()
            .strip_prefix("Server returned non-2xx status code: ")
        {
            return rest.get(..3)?.parse().ok();
        }
        next = err.source();
    }
    None
}

/// Whether an HTTP status says the store is unavailable for now rather
/// than refusing the request for good (#1355): 429 Too Many Requests (a
/// throttle), 502 Bad Gateway, 503 Service Unavailable (an S3 bucket's
/// `SlowDown`) or 504 Gateway Timeout. The one rule for every read: an
/// engine that reads a host outside a [`crate::DataStore`] (GeoTIFF's STAC
/// assets, through reqwest) types its answers by it too (#1523).
pub fn is_unavailable_status(status: u16) -> bool {
    matches!(status, 429 | 502 | 503 | 504)
}

/// Whether a failed request's last answer was an
/// [`is_unavailable_status`]. object_store retries each of them with
/// back-off, so one that reaches an error outlasted every retry.
pub(crate) fn unavailable(err: &object_store::Error) -> bool {
    http_status(err).is_some_and(is_unavailable_status)
        || lacks_sas_token(err)
        || std::error::Error::source(err).is_some_and(|err| err.is::<crate::fallback::BothDown>())
}

/// Why a failed read is worth asking of another source (#1560), if it is:
/// this one throttled it, or gave it no usable answer through every retry,
/// a transport failure, a 5xx or no SAS token. `None` for an answer that
/// stands: a 404 or any other 4xx, a redirect.
pub(crate) fn trouble(err: &object_store::Error) -> Option<crate::throttle::Trouble> {
    use crate::throttle::Trouble;
    match http_status(err) {
        Some(429 | 503) => Some(Trouble::Throttled),
        Some(500..) => Some(Trouble::Unreachable),
        Some(_) => None,
        None => (lacks_sas_token(err) || lost_in_transport(err)).then_some(Trouble::Unreachable),
    }
}

/// Whether a request had no answer: refused, reset, timed out, no DNS. A
/// body that does not decode is an answer.
fn lost_in_transport(err: &(dyn std::error::Error + 'static)) -> bool {
    use object_store::client::{HttpError, HttpErrorKind};
    std::iter::successors(Some(err), |err| err.source())
        .filter_map(|err| err.downcast_ref::<HttpError>())
        .any(|err| err.kind() != HttpErrorKind::Decode)
}

/// Whether a request failed for want of a SAS token its Azure container
/// takes ([`crate::azure::SasError`], #1560): the endpoint issues another,
/// so the source is unavailable for now, like one that throttles.
pub(crate) fn lacks_sas_token(err: &(dyn std::error::Error + 'static)) -> bool {
    std::iter::successors(Some(err), |err| err.source())
        .any(|err| err.is::<crate::azure::SasError>())
}

/// An object_store error's message with its causes, which object_store's
/// transport error leaves out (#16), and the URLs in it redacted: it names
/// the URL of a failed request, credentials, signature and all, and repeats
/// the body of the answer. Azure's leave the URL out.
pub(crate) fn message(err: &object_store::Error) -> String {
    ds_core::redact::error_chain(err)
}

/// The one way from object_store's errors to this crate's, so no message an
/// engine logs or returns holds a URL's secrets ([`message`], #1609).
impl From<object_store::Error> for StorageError {
    fn from(err: object_store::Error) -> Self {
        match &err {
            object_store::Error::NotFound { path, .. } => StorageError::NotFound(path.clone()),
            _ if unavailable(&err) => StorageError::Unavailable(message(&err)),
            object_store::Error::Generic { source, .. }
                if source.to_string().contains("timed out") =>
            {
                StorageError::Timeout(message(&err))
            }
            object_store::Error::Generic { source, .. }
                if source.to_string().contains("403")
                    || source.to_string().to_lowercase().contains("forbidden")
                    || source.to_string().to_lowercase().contains("access denied") =>
            {
                StorageError::PermissionDenied(message(&err))
            }
            _ => StorageError::Other(message(&err)),
        }
    }
}

#[cfg(test)]
mod tests {
    use ds_core::error::DataServerError;
    use object_store::path::Path;
    use object_store::ObjectStoreExt;

    use super::*;
    use crate::test_store::{RangeServer, QUICK_S3_RETRY};

    /// An S3 bucket holding `object`, on a server answering every request
    /// for it with `status` when one is given. Its `SlowDown`s back it off
    /// on a hundredth of the real times (#1530).
    fn bucket(status: Option<&'static str>) -> (RangeServer, crate::DataStore) {
        let server = RangeServer::new(b"0123456789", "2026-10-29T08:00:00Z".parse().unwrap());
        {
            let mut object = server.object.lock().unwrap();
            object.path = "/bucket/object".into();
            object.status = status;
        }
        let store = crate::s3_store_from_parts(&server.url, "bucket", QUICK_S3_RETRY).unwrap();
        // The store holds the bucket, and so its timing.
        drop(crate::test_util::quick_bucket_backoff(
            &server.url,
            "bucket",
        ));
        (server, store)
    }

    /// A bucket that answers every attempt with a 429, 502, 503 (an S3
    /// `SlowDown`) or 504 outlasts object_store's retries: the store is
    /// `Unavailable` (#1355), and so is every read of it, a refusal read
    /// included, with the status in its detail for the log. A 500 that
    /// outlasts them stays a storage error.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_bucket_that_keeps_refusing_is_unavailable() {
        let path = Path::from("object");
        for status in [
            "429 Too Many Requests",
            "502 Bad Gateway",
            "503 Slow Down",
            "504 Gateway Timeout",
        ] {
            let (_server, store) = bucket(Some(status));
            let raw = store.inner().get(&path).await.unwrap_err();
            assert!(
                matches!(StorageError::from(raw), StorageError::Unavailable(_)),
                "{status}"
            );
            let reads = [
                store.get(&path).map(drop),
                store.get_range(&path, 2..5).map(drop),
                store.head(&path).map(drop),
                store.head_or_refusal(&path).map(drop),
                store.get_or_refusal(&path, None).map(drop),
                store.get_range_or_refusal(&path, 2..5).map(drop),
            ];
            for read in reads {
                match read {
                    Err(DataServerError::Unavailable(detail)) => {
                        assert!(detail.contains(&status[..3]), "{detail}")
                    }
                    other => panic!("{status}: {other:?}"),
                }
            }
        }
        let (_server, store) = bucket(Some("500 Internal Server Error"));
        assert!(matches!(store.get(&path), Err(DataServerError::Storage(_))));
    }

    /// `test_util::FailingReads` fails a read as a bucket that keeps
    /// answering the same status does (#1523): the error is typed alike,
    /// `Unavailable` exactly where [`is_unavailable_status`] says so, with
    /// the status in its detail. HEADs still answer, and a store whose
    /// status is cleared serves its reads again.
    #[tokio::test(flavor = "multi_thread")]
    async fn failing_reads_fail_as_a_bucket_answering_that_status() {
        let path = Path::from("object");
        let failing = crate::test_util::FailingReads::default();
        failing.put("object", &b"0123456789"[..]);
        let failing = std::sync::Arc::new(failing);
        let store = crate::DataStore::new(failing.clone());
        for (code, status) in [
            (429, "429 Too Many Requests"),
            (502, "502 Bad Gateway"),
            (503, "503 Slow Down"),
            (504, "504 Gateway Timeout"),
            (500, "500 Internal Server Error"),
        ] {
            let (_server, bucket) = bucket(Some(status));
            let real = bucket.get_range(&path, 2..5).unwrap_err();
            failing.fail_with(Some(code));
            let reads = failing.reads();
            let errors = [
                store.get(&path).map(drop).unwrap_err(),
                store.get_range(&path, 2..5).map(drop).unwrap_err(),
                store
                    .get_range_or_refusal(&path, 2..5)
                    .map(drop)
                    .unwrap_err(),
            ];
            assert_eq!(failing.reads() - reads, 3, "{status}");
            for error in errors {
                assert_eq!(
                    std::mem::discriminant(&error),
                    std::mem::discriminant(&real),
                    "{status}: {error:?} against {real:?}"
                );
                assert_eq!(
                    matches!(error, DataServerError::Unavailable(_)),
                    is_unavailable_status(code),
                    "{status}"
                );
                assert!(error.to_string().contains(&status[..3]), "{error}");
            }
            assert!(store.head(&path).is_ok(), "{status}: HEADs answer");
        }
        failing.fail_with(None);
        assert_eq!(store.get_range(&path, 2..5).unwrap(), &b"234"[..]);
    }

    /// A bucket that throttles twice and then answers serves the read:
    /// the retries outlast a passing `SlowDown`.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_passing_slowdown_serves_the_read() {
        let (server, store) = bucket(None);
        server
            .object
            .lock()
            .unwrap()
            .fail_next
            .extend(["503 Slow Down", "503 Slow Down"]);
        let read = store.get_range(&Path::from("object"), 2..5).unwrap();
        assert_eq!(read, &b"234"[..]);
        assert!(server.object.lock().unwrap().fail_next.is_empty());
    }

    /// A connection that fails says why, which the transport's own message
    /// leaves to its sources (#16).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_refused_connection_is_named_as_the_cause() {
        // A port nothing listens on: bound, then released.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        let store = crate::s3_store_from_parts(&url, "bucket", QUICK_S3_RETRY).unwrap();
        let error = store.get(&Path::from("object")).unwrap_err().to_string();
        assert!(error.contains("os error"), "{error}");
        assert_eq!(error.matches("os error").count(), 1, "{error}");
    }

    /// object_store names the URL of a failed request, and an answer's body
    /// can repeat it: neither puts the store URL's credentials or token in
    /// an error (#1609).
    #[tokio::test(flavor = "multi_thread")]
    async fn an_error_shows_no_secret_of_the_stores_url() {
        let server = RangeServer::new(b"0123456789", "2026-10-29T08:00:00Z".parse().unwrap());
        let address = server.url.strip_prefix("http://").unwrap();
        let url = format!("http://user:s3cret@{address}/object?sig=s3cret");
        let (store, path) = crate::build_http_store(&url).unwrap();
        server.object.lock().unwrap().path = "/object".into();
        server.object.lock().unwrap().status = Some("403 Forbidden");
        let raw = store.inner().get(&path).await.unwrap_err();
        assert!(raw.to_string().contains("s3cret"), "{raw}");
        let requests = [crate::DocumentRequest {
            path: path.clone(),
            query: Some("token=s3cret".into()),
        }];
        let errors = [
            store.get(&path).unwrap_err(),
            store.get_range(&path, 2..5).unwrap_err(),
            store.head(&path).unwrap_err(),
            store
                .get_query_documents(&requests, 1, 1024, crate::FetchBudget::Request)
                .unwrap()
                .remove(0)
                .unwrap_err(),
        ];
        for error in errors {
            let shown = format!("{error} {error:?}");
            assert!(
                shown.contains("403") && !shown.contains("s3cret"),
                "{shown}"
            );
        }
        let shown = message(&object_store::Error::Generic {
            store: "S3",
            source: "refused https://b.example/k?X-Amz-Signature=s3cret: denied".into(),
        });
        assert_eq!(
            shown,
            "Generic S3 error: refused https://b.example/k: denied"
        );
    }
}
