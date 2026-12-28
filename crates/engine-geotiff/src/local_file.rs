//! A local GeoTIFF read by position, never through a memory mapping.
//!
//! The scan opens each local file it catalogues once, and every read of it
//! goes through that handle (#204, #234): map renders, the u8 fast path,
//! overviews and EDR. A read is a positional read (`pread`, `seek_read` on
//! Windows) that ends at the length the file had when it was opened. A
//! read before that length that finds the file's end is an error,
//! [`is_shortened`], which the reader answers as a failed read: 503
//! `ResourceExhausted` for that request, until the next scan sees the new
//! size and mtime and reads the file again. A memory mapping cannot
//! answer that way: reading a mapped page past the file's new end raises
//! SIGBUS rather than an error. So no local file is mapped.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The buffer between the tiff decoder and the file. The decoder reads a
/// header's entries a few bytes at a time and seeks to each tag's values;
/// with this buffer opening a COG's overview costs a few reads, within
/// microseconds of reading the same bytes from memory, and a tile read
/// costs what its decompression does.
pub(crate) const READ_BUFFER_BYTES: usize = 8 * 1024;

/// A local file read by position: each read names its offset, so any
/// number of decoders read one handle at once, each at its own position.
pub(crate) struct LocalFileReader {
    file: Arc<File>,
    /// The file's length when it was opened, which its header and tile
    /// offsets were parsed against: reads end here, as they would on those
    /// bytes, whatever the file has grown to since.
    len: u64,
    pos: u64,
}

impl LocalFileReader {
    pub(crate) fn new(file: Arc<File>, len: u64) -> Self {
        Self { file, len, pos: 0 }
    }
}

impl Read for LocalFileReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let left = self.len.saturating_sub(self.pos);
        let want = buf.len().min(usize::try_from(left).unwrap_or(usize::MAX));
        if want == 0 {
            return Ok(0);
        }
        let read = read_at(&self.file, &mut buf[..want], self.pos)?;
        if read == 0 {
            // The file ends before the length it was opened with: it has
            // been shortened since. An error, not `Ok(0)`, so a decompressor
            // between this reader and the decoder passes it on as it is.
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                Shortened {
                    offset: self.pos,
                    opened: self.len,
                },
            ));
        }
        self.pos += read as u64;
        Ok(read)
    }
}

/// What a read meets at the end of a file shortened since it was opened.
#[derive(Debug)]
struct Shortened {
    offset: u64,
    opened: u64,
}

impl std::fmt::Display for Shortened {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the file ends before byte {} of the {} it was opened with",
            self.offset, self.opened
        )
    }
}

impl std::error::Error for Shortened {}

/// Whether `error` is a read past the current end of a local file
/// shortened since it was opened, as opposed to a read that ends where the
/// file's own length does (offsets past its end: a malformed file).
pub(crate) fn is_shortened(error: &io::Error) -> bool {
    error.get_ref().is_some_and(|inner| inner.is::<Shortened>())
}

/// How often a read past a local file's current end is logged, at most,
/// process-wide: every request reading the file fails the same way until
/// the next poll.
const SHORTENED_WARN_INTERVAL: Duration = Duration::from_secs(60);

static LAST_SHORTENED_WARN: Mutex<Option<Instant>> = Mutex::new(None);

/// Log a read past the current end of the local file at `path`, at most
/// once per [`SHORTENED_WARN_INTERVAL`].
pub(crate) fn warn_shortened(path: &Path, error: &io::Error) {
    let mut last = LAST_SHORTENED_WARN
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if last.is_some_and(|at| at.elapsed() < SHORTENED_WARN_INTERVAL) {
        return;
    }
    *last = Some(Instant::now());
    drop(last);
    tracing::warn!(
        "Local file {} is shorter than when it was catalogued ({error}); its reads \
         answer 503 until the next poll reads it again. Replace local files by \
         rename, not in place",
        path.display()
    );
}

impl Seek for LocalFileReader {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let target = match to {
            SeekFrom::Start(offset) => Some(offset),
            SeekFrom::End(delta) => self.len.checked_add_signed(delta),
            SeekFrom::Current(delta) => self.pos.checked_add_signed(delta),
        };
        self.pos = target.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "seek to a negative or overflowing position",
            )
        })?;
        Ok(self.pos)
    }
}

#[cfg(unix)]
fn read_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    std::os::unix::fs::FileExt::read_at(file, buf, offset)
}

#[cfg(windows)]
fn read_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    std::os::windows::fs::FileExt::seek_read(file, buf, offset)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufReader, Write};

    /// A scratch file holding `bytes`, removed on drop.
    struct Scratch(std::path::PathBuf);

    impl Scratch {
        fn new(tag: &str, bytes: &[u8]) -> Self {
            let path = std::env::temp_dir().join(format!(
                "meteocore_local_file_{tag}_{}_{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::File::create(&path)
                .unwrap()
                .write_all(bytes)
                .unwrap();
            Self(path)
        }

        fn open(&self) -> Arc<File> {
            Arc::new(File::open(&self.0).unwrap())
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[test]
    fn reads_and_seeks_as_a_cursor_over_the_same_bytes() {
        let bytes: Vec<u8> = (0..=255u8).cycle().take(20_000).collect();
        let scratch = Scratch::new("cursor", &bytes);
        let mut file = BufReader::with_capacity(
            READ_BUFFER_BYTES,
            LocalFileReader::new(scratch.open(), bytes.len() as u64),
        );
        let mut memory = std::io::Cursor::new(&bytes);
        for to in [
            SeekFrom::Start(0),
            SeekFrom::Start(9_000),
            SeekFrom::Current(-5_000),
            SeekFrom::End(-100),
            SeekFrom::Start(19_990),
        ] {
            assert_eq!(file.seek(to).unwrap(), memory.seek(to).unwrap());
            let (mut a, mut b) = (Vec::new(), Vec::new());
            (&mut file).take(300).read_to_end(&mut a).unwrap();
            (&mut memory).take(300).read_to_end(&mut b).unwrap();
            assert_eq!(a, b);
        }
        assert!(file.seek(SeekFrom::Current(-1_000_000)).is_err());
    }

    /// Reads end at the length the file was opened with, as a mapping of
    /// it would, even where the file holds more bytes now.
    #[test]
    fn reads_end_at_the_opened_length() {
        let scratch = Scratch::new("opened_length", &[7u8; 100]);
        let mut reader = LocalFileReader::new(scratch.open(), 60);
        let mut all = Vec::new();
        reader.read_to_end(&mut all).unwrap();
        assert_eq!(all, [7u8; 60]);
    }

    /// A file shorter than the length it was catalogued with: a read past
    /// its end is an `UnexpectedEof` error that [`is_shortened`] tells
    /// apart, through a buffer too, and a read before it still answers.
    #[test]
    fn a_read_past_the_files_current_end_is_an_error() {
        let scratch = Scratch::new("short", &[1u8; 100]);
        let mut reader = LocalFileReader::new(scratch.open(), 1_000);
        reader.seek(SeekFrom::Start(90)).unwrap();
        let mut buf = [0u8; 20];
        let error = reader.read_exact(&mut buf).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
        assert!(is_shortened(&error), "{error}");

        let mut buffered = BufReader::new(LocalFileReader::new(scratch.open(), 1_000));
        let error = buffered.read_to_end(&mut Vec::new()).unwrap_err();
        assert!(is_shortened(&error), "{error}");

        reader.seek(SeekFrom::Start(10)).unwrap();
        reader.read_exact(&mut buf).unwrap();
        assert_eq!(buf, [1u8; 20]);
    }

    /// A read that ends at the length the file was opened with, as one at
    /// an offset past a whole file's end does, is not a shortened file.
    #[test]
    fn a_read_past_the_opened_length_is_not_a_shortened_file() {
        let scratch = Scratch::new("whole", &[1u8; 100]);
        let mut reader = LocalFileReader::new(scratch.open(), 100);
        reader.seek(SeekFrom::Start(90)).unwrap();
        let error = reader.read_exact(&mut [0u8; 20]).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
        assert!(!is_shortened(&error));
    }
}
