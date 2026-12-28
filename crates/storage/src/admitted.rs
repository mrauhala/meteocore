//! Whole-object GET bodies collected into one buffer of the size the GET
//! advertised, reserved fallibly up front and never grown past it: the one
//! collector of every whole-object read of [`DataStore`], admitted or not.

use super::*;
use futures::TryStreamExt;
use object_store::{GetResult, GetResultPayload};

impl DataStore {
    /// Optional full-object read with admission after GET headers, before body
    /// collection. The caller must retain its reservation through use of the
    /// returned bytes. No preliminary HEAD request or size/GET race is needed.
    /// Bodies exceeding the advertised size are rejected before growing the
    /// destination buffer. Missing objects do not invoke `admit`.
    pub fn get_opt_admitted(
        &self,
        path: &ObjectPath,
        admit: impl FnOnce(u64) -> Result<(), DataServerError>,
    ) -> Result<Option<Bytes>, DataServerError> {
        let bytes = self.block_on_result(None, FetchBudget::Request, Some(path), async {
            let result = match self.inner.get(path).await {
                Ok(result) => result,
                Err(object_store::Error::NotFound { .. }) => return Ok(None),
                Err(error) => return Err(StorageError::from(error).into()),
            };
            let size = result
                .range
                .end
                .checked_sub(result.range.start)
                .ok_or(DataServerError::ResourceExhausted)?;
            admit(size)?;
            collect(result, size)
                .await
                .map(Some)
                .map_err(Uncollected::admitted)
        })?;
        if let Some(bytes) = &bytes {
            self.bytes_read
                .fetch_add(bytes.len() as u64, Ordering::Relaxed);
        }
        Ok(bytes)
    }
}

/// The body of `result`, a whole-object GET of `path`. A GET advertising
/// more than `max_bytes` is refused before any of its body is read, so a
/// caller's cap holds whatever a HEAD or a listing said before; without
/// one, the advertised size is still only reserved fallibly ([`collect`]).
pub(crate) async fn collect_whole(
    path: &ObjectPath,
    result: GetResult,
    max_bytes: Option<u64>,
) -> Result<Bytes, DataServerError> {
    collect_capped(path, result, max_bytes)
        .await?
        .into_bytes(path)
}

/// What a whole-object read under a size cap found.
#[derive(Debug)]
pub enum Capped {
    Read(Bytes),
    /// The GET advertised `size` bytes, over the `cap`: none of its body was
    /// read.
    Over {
        size: u64,
        cap: u64,
    },
}

impl Capped {
    /// The body, or the `Storage` error of an object over the cap.
    pub(crate) fn into_bytes(self, path: &ObjectPath) -> Result<Bytes, DataServerError> {
        match self {
            Self::Read(bytes) => Ok(bytes),
            Self::Over { size, cap } => Err(DataServerError::Storage(format!(
                "object `{path}` is {size} bytes — exceeds the {cap}-byte limit"
            ))),
        }
    }
}

/// [`collect_whole`], an object over the cap told apart from a failed read.
pub(crate) async fn collect_capped(
    path: &ObjectPath,
    result: GetResult,
    max_bytes: Option<u64>,
) -> Result<Capped, DataServerError> {
    let range = result.range.clone();
    let Some(size) = range.end.checked_sub(range.start) else {
        return Err(DataServerError::Storage(format!(
            "object `{path}`: the response names the range {range:?}"
        )));
    };
    if let Some(cap) = max_bytes.filter(|&cap| size > cap) {
        return Ok(Capped::Over { size, cap });
    }
    collect(result, size)
        .await
        .map(Capped::Read)
        .map_err(|e| e.of_object(path, size))
}

/// Why [`collect`] returned no body.
#[derive(Debug)]
enum Uncollected {
    /// The advertised size could not be reserved.
    Unreservable,
    /// The body ran past its advertised size.
    Longer,
    /// The body ended after this many bytes, short of its advertised size.
    Shorter(usize),
    /// The store failed while the body was read.
    Store(object_store::Error),
}

impl Uncollected {
    /// As [`DataStore::get_opt_admitted`] answers it: a body that does not
    /// fit its admitted size is `ResourceExhausted`.
    fn admitted(self) -> DataServerError {
        match self {
            Self::Unreservable | Self::Longer => DataServerError::ResourceExhausted,
            Self::Shorter(_) => DataServerError::Storage(
                "Object body length differs from its advertised size".into(),
            ),
            Self::Store(e) => StorageError::from(e).into(),
        }
    }

    /// As a whole-object read of `path`, advertised as `size` bytes,
    /// answers it: the store's own failure as the store typed it, anything
    /// else a `Storage` error naming the object.
    fn of_object(self, path: &ObjectPath, size: u64) -> DataServerError {
        let detail = match self {
            Self::Store(e) => return StorageError::from(e).into(),
            Self::Unreservable => format!("{size} bytes advertised cannot be reserved"),
            Self::Longer => format!("body runs past the {size} bytes advertised"),
            Self::Shorter(read) => format!("body ends after {read} of the {size} bytes advertised"),
        };
        DataServerError::Storage(format!("object `{path}`: {detail}"))
    }
}

/// The body of `result` in one buffer of its advertised `size`, reserved
/// fallibly before any of it is read: a size no allocation can hold is the
/// caller's error, and the process carries on. A body that runs past
/// `size` is refused before the buffer grows, and one that ends short of it
/// is refused too. A local file is read in one blocking read, as
/// object_store reads it.
async fn collect(result: GetResult, size: u64) -> Result<Bytes, Uncollected> {
    let size = usize::try_from(size).map_err(|_| Uncollected::Unreservable)?;
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(size)
        .map_err(|_| Uncollected::Unreservable)?;
    let bytes = match result.payload {
        GetResultPayload::File(file, _) => {
            let start = result.range.start;
            let read = move || read_file(file, start, size, bytes);
            match tokio::runtime::Handle::try_current() {
                Ok(runtime) => runtime
                    .spawn_blocking(read)
                    .await
                    .map_err(|e| local_error(std::io::Error::other(e)))??,
                Err(_) => read()?,
            }
        }
        GetResultPayload::Stream(mut stream) => {
            while let Some(part) = stream.try_next().await.map_err(Uncollected::Store)? {
                if part.len() > size - bytes.len() {
                    return Err(Uncollected::Longer);
                }
                bytes.extend_from_slice(&part);
            }
            bytes
        }
    };
    if bytes.len() != size {
        return Err(Uncollected::Shorter(bytes.len()));
    }
    Ok(bytes.into())
}

/// `size` bytes of `file` from `start` into `bytes`, reserved for them: a
/// file that has grown since it was opened is read to its size then, one
/// that has shrunk comes back short.
fn read_file(
    mut file: std::fs::File,
    start: u64,
    size: usize,
    mut bytes: Vec<u8>,
) -> Result<Vec<u8>, Uncollected> {
    use std::io::{Read, Seek, SeekFrom};
    file.seek(SeekFrom::Start(start)).map_err(local_error)?;
    file.take(size as u64)
        .read_to_end(&mut bytes)
        .map_err(local_error)?;
    Ok(bytes)
}

/// A failed read of a local file, as object_store's `LocalFileSystem`
/// reports one.
fn local_error(source: std::io::Error) -> Uncollected {
    Uncollected::Store(object_store::Error::Generic {
        store: "LocalFileSystem",
        source: Box::new(source),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::{stream, StreamExt};

    fn response(size: u64, parts: Vec<&'static [u8]>) -> object_store::GetResult {
        object_store::GetResult {
            payload: object_store::GetResultPayload::Stream(
                stream::iter(parts.into_iter().map(|part| Ok(Bytes::from_static(part)))).boxed(),
            ),
            meta: ObjectMeta {
                location: ObjectPath::from("chunk"),
                last_modified: chrono::Utc::now(),
                size,
                e_tag: None,
                version: None,
            },
            range: 0..size,
            attributes: Default::default(),
            extensions: Default::default(),
        }
    }

    #[tokio::test]
    async fn collection_checks_actual_body_against_admitted_size() {
        assert_eq!(
            collect(response(4, vec![b"ab", b"cd"]), 4).await.unwrap(),
            b"abcd"[..]
        );
        assert!(matches!(
            collect(response(4, vec![b"ab", b"cde"]), 4).await,
            Err(Uncollected::Longer)
        ));
        assert!(matches!(
            collect(response(4, vec![b"abc"]), 4).await,
            Err(Uncollected::Shorter(3))
        ));
        assert!(collect(response(0, vec![]), 0).await.unwrap().is_empty());
        // An advertised size no address space holds is refused without
        // an allocation, and without reading the body.
        assert!(matches!(
            collect(response(1 << 63, vec![b"ab", b"cd"]), 1 << 63).await,
            Err(Uncollected::Unreservable)
        ));
    }

    /// `get_opt_admitted` keeps its answers: a body that does not fit what
    /// was admitted is `ResourceExhausted`, a short one a `Storage` error.
    #[test]
    fn admitted_answers_keep_their_variants() {
        assert!(matches!(
            Uncollected::Longer.admitted(),
            DataServerError::ResourceExhausted
        ));
        assert!(matches!(
            Uncollected::Unreservable.admitted(),
            DataServerError::ResourceExhausted
        ));
        assert!(matches!(
            Uncollected::Shorter(1).admitted(),
            DataServerError::Storage(_)
        ));
    }

    /// A local file is read whole in one read, whatever its size against
    /// object_store's 8 KiB stream chunks, and a file shorter than its
    /// opened size is refused.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_local_file_is_collected_whole() {
        let dir = tempfile::tempdir().unwrap();
        let body: Vec<u8> = (0..100_000u32).map(|i| i as u8).collect();
        std::fs::write(dir.path().join("file.bin"), &body).unwrap();
        let store = object_store::local::LocalFileSystem::new_with_prefix(dir.path()).unwrap();
        let path = ObjectPath::from("file.bin");
        let result = store.get(&path).await.unwrap();
        assert!(matches!(result.payload, GetResultPayload::File(..)));
        assert_eq!(
            collect_whole(&path, result, Some(100_000)).await.unwrap(),
            body[..]
        );

        let result = store.get(&path).await.unwrap();
        std::fs::write(dir.path().join("file.bin"), &body[..10]).unwrap();
        assert!(matches!(
            collect(result, 100_000).await,
            Err(Uncollected::Shorter(10))
        ));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn admitted_get_preserves_missing_errors_and_successful_byte_counts() {
        let store = DataStore::new(Arc::new(object_store::memory::InMemory::new()));
        let path = ObjectPath::from("chunk");
        assert!(store
            .get_opt_admitted(&path, |_| panic!("missing payload must not reserve"))
            .unwrap()
            .is_none());
        store
            .inner
            .put(&path, Bytes::from_static(b"abc").into())
            .await
            .unwrap();
        assert!(matches!(
            store.get_opt_admitted(&path, |_| Err(DataServerError::ResourceExhausted)),
            Err(DataServerError::ResourceExhausted)
        ));
        assert_eq!(store.bytes_read(), 0);
        assert_eq!(
            store
                .get_opt_admitted(&path, |size| {
                    assert_eq!(size, 3);
                    Ok(())
                })
                .unwrap()
                .unwrap(),
            b"abc"[..]
        );
        assert_eq!(store.bytes_read(), 3);
    }

    /// A store whose GETs advertise `get_size` bytes and send `frames`, its
    /// HEADs `head_size`.
    fn advertising(
        head_size: u64,
        get_size: u64,
        frames: Vec<&'static [u8]>,
    ) -> (DataStore, Arc<std::sync::atomic::AtomicUsize>) {
        let store = crate::test_store::Advertising {
            head_size,
            get_size,
            frames,
            ..Default::default()
        };
        let frames_read = store.frames_read.clone();
        (DataStore::new(Arc::new(store)), frames_read)
    }

    fn over_the_cap(result: &Result<Bytes, DataServerError>) -> bool {
        matches!(result, Err(DataServerError::Storage(e)) if e.contains("exceeds the"))
    }

    /// `get_many`'s cap holds on the GET itself: a GET advertising more
    /// than the cap is that slot's error before any of its body is read,
    /// whatever a HEAD of the object said.
    #[tokio::test(flavor = "multi_thread")]
    async fn get_many_caps_the_get_whatever_the_head_said() {
        const CAP: u64 = 8 * 1024;
        let path = ObjectPath::from("feed.xml");
        let (store, frames_read) = advertising(10, CAP + 1, vec![b"ab", b"cd"]);
        let slots = store
            .get_many(std::slice::from_ref(&path), 1, Some(CAP))
            .unwrap();
        assert!(over_the_cap(&slots[0]), "{:?}", slots[0]);
        let slots = store
            .get_many_with_budget(
                std::slice::from_ref(&path),
                1,
                Some(CAP),
                FetchBudget::Background,
            )
            .unwrap();
        assert!(over_the_cap(&slots[0]), "{:?}", slots[0]);
        assert_eq!(frames_read.load(Ordering::SeqCst), 0, "no body was read");
        assert_eq!(store.bytes_read(), 0);

        // An object within the cap reads whole, whatever its HEAD said.
        let (store, _) = advertising(CAP + 1, 4, vec![b"ab", b"cd"]);
        let slots = store
            .get_many(std::slice::from_ref(&path), 1, Some(CAP))
            .unwrap();
        assert_eq!(slots[0].as_ref().unwrap(), &b"abcd"[..]);
        assert_eq!(store.bytes_read(), 4);
    }

    /// The `_or_refusal` whole-object reads hold their cap on the GET too,
    /// started or not, and read an object within it.
    #[tokio::test(flavor = "multi_thread")]
    async fn capped_whole_reads_refuse_a_larger_get_before_its_body() {
        const CAP: u64 = 64;
        let path = ObjectPath::from("volume.h5");
        let handle = tokio::runtime::Handle::current();
        let (store, frames_read) = advertising(4, CAP + 1, vec![b"ab", b"cd"]);
        let read = store.get_or_refusal(&path, Some(CAP));
        assert!(over_the_cap(&read.map(|_| Bytes::new())));
        let started = store
            .start_get_or_refusal(&path, Some(CAP), &handle)
            .wait(None);
        assert!(over_the_cap(&started.map(|_| Bytes::new())));
        assert_eq!(frames_read.load(Ordering::SeqCst), 0, "no body was read");

        let (store, _) = advertising(CAP + 1, 4, vec![b"ab", b"cd"]);
        assert_eq!(
            store.get_or_refusal(&path, Some(CAP)).unwrap(),
            crate::ReadAnswer::Read(Bytes::from_static(b"abcd"))
        );
        assert_eq!(
            store
                .start_get_or_refusal(&path, Some(CAP), &handle)
                .wait(None)
                .unwrap(),
            crate::ReadAnswer::Read(Bytes::from_static(b"abcd"))
        );
        assert_eq!(store.bytes_read(), 8);
    }

    /// Without a cap, a GET advertising a size no buffer can hold is an
    /// error on every whole-object read, its body unread.
    #[tokio::test(flavor = "multi_thread")]
    async fn whole_reads_refuse_an_advertised_size_no_buffer_can_hold() {
        let path = ObjectPath::from("index.idx");
        let (store, frames_read) = advertising(4, 1 << 63, vec![b"ab", b"cd"]);
        let unreservable = |result: Result<Bytes, DataServerError>| matches!(&result, Err(DataServerError::Storage(e)) if e.contains("cannot be reserved"));
        assert!(unreservable(store.get(&path)));
        assert!(unreservable(
            store.get_with_budget(&path, FetchBudget::Background)
        ));
        assert!(unreservable(store.get_opt(&path).map(|_| Bytes::new())));
        assert!(unreservable(
            store.get_or_refusal(&path, None).map(|_| Bytes::new())
        ));
        let handle = tokio::runtime::Handle::current();
        assert!(unreservable(
            store
                .start_get_or_refusal(&path, None, &handle)
                .wait(None)
                .map(|_| Bytes::new())
        ));
        let mut slots = store
            .get_many(std::slice::from_ref(&path), 1, None)
            .unwrap();
        assert!(unreservable(slots.remove(0)));
        assert_eq!(frames_read.load(Ordering::SeqCst), 0, "no body was read");
        assert_eq!(store.bytes_read(), 0);
    }

    /// A body that runs past the size its GET advertised, or ends short of
    /// it, is refused rather than returned.
    #[tokio::test(flavor = "multi_thread")]
    async fn whole_reads_refuse_a_body_unlike_its_advertised_size() {
        let path = ObjectPath::from("scan.nc");
        let (store, _) = advertising(4, 4, vec![b"ab", b"cde"]);
        assert!(matches!(
            store.get(&path),
            Err(DataServerError::Storage(e)) if e.contains("runs past")
        ));
        let (store, _) = advertising(4, 4, vec![b"ab", b"c"]);
        assert!(matches!(
            store.get_opt(&path),
            Err(DataServerError::Storage(e)) if e.contains("ends after 3")
        ));
        assert_eq!(store.bytes_read(), 0);
        let (store, _) = advertising(4, 4, vec![b"ab", b"cd"]);
        assert_eq!(store.get(&path).unwrap(), &b"abcd"[..]);
    }
}
