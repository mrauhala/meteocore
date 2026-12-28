//! A local Azure Blob container with a SAS token endpoint, for the tests of
//! `azure.rs` and of the engines that read one (#1560).

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use chrono::{DateTime, Utc};
use ds_core::config::AzureSourceConfig;

/// In every token a [`BlobServer`] issues, and nowhere else: a log or an
/// error holding it has leaked one.
pub const TOKEN_SECRET: &str = "s3cretSignature";

const CONTAINER: &str = "ecmwf";

#[derive(Debug, Default)]
struct Served {
    blobs: BTreeMap<String, Vec<u8>>,
    token_life: Duration,
    /// When each token issued expires, by its number; `None` once revoked.
    tokens: Vec<Option<DateTime<Utc>>>,
    token_status: Option<&'static str>,
    blob_status: Option<&'static str>,
    requests: Vec<String>,
    refusals: usize,
    dropping: bool,
}

/// An HTTP server on 127.0.0.1 serving one container, `ecmwf`: GET, ranged
/// GET, HEAD and LIST of its blobs with a token it issued at `/token` that
/// has neither expired nor been revoked, a 403 without one.
#[derive(Debug)]
pub struct BlobServer {
    url: String,
    served: Arc<Mutex<Served>>,
    stop: Arc<AtomicBool>,
    listening: Option<std::thread::JoinHandle<()>>,
}

fn lock(served: &Mutex<Served>) -> MutexGuard<'_, Served> {
    served.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Default for BlobServer {
    fn default() -> Self {
        Self::new()
    }
}

impl BlobServer {
    /// An empty container whose tokens live 45 minutes.
    pub fn new() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let served = Arc::new(Mutex::new(Served {
            token_life: Duration::from_secs(45 * 60),
            ..Served::default()
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let (serving, stopping) = (served.clone(), stop.clone());
        let listening = std::thread::spawn(move || {
            for stream in listener.incoming() {
                if stopping.load(Ordering::SeqCst) {
                    return;
                }
                let serving = serving.clone();
                std::thread::spawn(move || {
                    // A client that goes away ends its connection only.
                    let _ = stream.and_then(|stream| answer(stream, &serving));
                });
            }
        });
        Self {
            url,
            served,
            stop,
            listening: Some(listening),
        }
    }

    /// The source settings that read this container.
    pub fn source(&self) -> AzureSourceConfig {
        AzureSourceConfig {
            account: "testaccount".into(),
            container: CONTAINER.into(),
            token_url: format!("{}/token", self.url).into(),
            endpoint: Some(self.url.clone().into()),
        }
    }

    /// The container's label, as the `storage` span and `/metrics` name it.
    pub fn label(&self) -> String {
        format!("{}/{CONTAINER}", self.url.trim_start_matches("http://"))
    }

    pub fn put(&self, key: &str, bytes: impl Into<Vec<u8>>) {
        lock(&self.served).blobs.insert(key.into(), bytes.into());
    }

    /// Issue tokens that live `life` from now on.
    pub fn set_token_life(&self, life: Duration) {
        lock(&self.served).token_life = life;
    }

    /// Refuse every token issued so far.
    pub fn revoke_tokens(&self) {
        lock(&self.served).tokens.iter_mut().for_each(|t| *t = None);
    }

    /// Answer token requests with this status line instead, such as `503
    /// Service Unavailable`; `None` issues tokens again.
    pub fn fail_tokens(&self, status: Option<&'static str>) {
        lock(&self.served).token_status = status;
    }

    /// Answer every request for the container with this status line instead;
    /// `None` serves it again.
    pub fn fail_blobs(&self, status: Option<&'static str>) {
        lock(&self.served).blob_status = status;
    }

    /// Close every connection without an answer, the token endpoint's too,
    /// its request noted as `DROPPED`.
    pub fn drop_connections(&self, dropping: bool) {
        lock(&self.served).dropping = dropping;
    }

    /// Tokens issued so far.
    pub fn tokens_issued(&self) -> usize {
        lock(&self.served).tokens.len()
    }

    /// Requests refused with a 403 for want of a valid token.
    pub fn refusals(&self) -> usize {
        lock(&self.served).refusals
    }

    /// The container's requests since the last call, as `GET key`, `HEAD
    /// key` or `LIST prefix`.
    pub fn take_requests(&self) -> Vec<String> {
        std::mem::take(&mut lock(&self.served).requests)
    }
}

impl Drop for BlobServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Wakes the listener.
        let _ = TcpStream::connect(self.url.trim_start_matches("http://"));
        if let Some(listening) = self.listening.take() {
            let _ = listening.join();
        }
    }
}

/// Answer the one request of `stream`, and close it.
fn answer(mut stream: TcpStream, served: &Mutex<Served>) -> std::io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut request = Vec::new();
    let mut buf = [0; 4096];
    while !request.windows(4).any(|w| w == b"\r\n\r\n") {
        let read = stream.read(&mut buf)?;
        if read == 0 {
            return Ok(());
        }
        request.extend_from_slice(&buf[..read]);
    }
    let request = String::from_utf8_lossy(&request).into_owned();
    let response = {
        let mut served = lock(served);
        if served.dropping {
            served.requests.push("DROPPED".into());
            return Ok(());
        }
        respond(&mut served, &request)
    };
    stream.write_all(&response)
}

fn response(status: &str, headers: &str, length: usize, body: &[u8]) -> Vec<u8> {
    let mut response = format!(
        "HTTP/1.1 {status}\r\n{headers}Content-Length: {length}\r\nConnection: close\r\n\r\n"
    )
    .into_bytes();
    response.extend_from_slice(body);
    response
}

fn respond(served: &mut Served, request: &str) -> Vec<u8> {
    let empty = |status: &str| response(status, "", 0, b"");
    let mut fields = request.split_whitespace();
    let method = fields.next().unwrap_or_default();
    let target = fields.next().unwrap_or_default();
    // Its host is not read.
    let url = url::Url::parse("http://blobs.test")
        .and_then(|base| base.join(target))
        .unwrap();
    let query: BTreeMap<String, String> = url.query_pairs().into_owned().collect();

    if url.path() == "/token" {
        if let Some(status) = served.token_status {
            return empty(status);
        }
        let expiry = Utc::now() + served.token_life;
        let at = expiry.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let number = served.tokens.len();
        served.tokens.push(Some(expiry));
        let body = format!(
            "{{\"msft:expiry\":\"{at}\",\"token\":\"sv=2024-08-04&se={}&sp=rl&sig={TOKEN_SECRET}%2B{number}%3D\"}}",
            at.replace(':', "%3A")
        );
        return response("200 OK", "", body.len(), body.as_bytes());
    }

    let path = percent_encoding::percent_decode_str(url.path()).decode_utf8_lossy();
    let Some(key) = path
        .strip_prefix(&format!("/{CONTAINER}"))
        .map(|key| key.trim_start_matches('/'))
    else {
        return empty("404 Not Found");
    };
    let listing = query.get("comp").is_some_and(|comp| comp == "list");
    let prefix = query.get("prefix").map(String::as_str).unwrap_or_default();
    served.requests.push(match listing {
        true => format!("LIST {prefix}"),
        false => format!("{method} {key}"),
    });
    if let Some(status) = served.blob_status {
        return empty(status);
    }
    let valid = query
        .get("sig")
        .and_then(|sig| sig.strip_prefix(TOKEN_SECRET)?.strip_prefix('+'))
        .and_then(|number| number.strip_suffix('=')?.parse::<usize>().ok())
        .and_then(|number| *served.tokens.get(number)?)
        .is_some_and(|expiry| Utc::now() < expiry);
    if !valid {
        served.refusals += 1;
        return empty("403 Server failed to authenticate the request");
    }

    let modified = "Mon, 06 Apr 2026 08:00:00 GMT";
    if listing {
        let mut writer = quick_xml::Writer::new(Vec::new());
        let blobs = served
            .blobs
            .iter()
            .filter(|(key, _)| key.starts_with(prefix));
        write_listing(&mut writer, blobs, modified).unwrap();
        let body = writer.into_inner();
        return response("200 OK", "", body.len(), &body);
    }
    let Some(blob) = served.blobs.get(key) else {
        return empty("404 The specified blob does not exist");
    };
    let mut headers = format!("Last-Modified: {modified}\r\nETag: \"0x1\"\r\n");
    let range = request
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("range").then_some(value)
        })
        .and_then(|value| value.trim().strip_prefix("bytes=")?.split_once('-'));
    let (status, body) = match range {
        Some((start, end)) => {
            let start: usize = start.parse().unwrap();
            let end = end.parse::<usize>().map_or(blob.len(), |end| end + 1);
            let end = end.min(blob.len());
            if start >= end {
                return empty("416 The range specified is invalid");
            }
            headers.push_str(&format!(
                "Content-Range: bytes {start}-{}/{}\r\n",
                end - 1,
                blob.len()
            ));
            ("206 Partial Content", &blob[start..end])
        }
        None => ("200 OK", &blob[..]),
    };
    let sent = if method == "HEAD" { &[] } else { body };
    response(status, &headers, body.len(), sent)
}

/// The container's `EnumerationResults`, one page.
fn write_listing<'a>(
    writer: &mut quick_xml::Writer<Vec<u8>>,
    blobs: impl Iterator<Item = (&'a String, &'a Vec<u8>)>,
    modified: &str,
) -> std::io::Result<()> {
    use quick_xml::events::BytesText;
    writer
        .create_element("EnumerationResults")
        .write_inner_content(|writer| {
            writer
                .create_element("Blobs")
                .write_inner_content(|writer| {
                    for (key, body) in blobs {
                        writer
                            .create_element("Blob")
                            .write_inner_content(|writer| {
                                writer
                                    .create_element("Name")
                                    .write_text_content(BytesText::new(key))?;
                                writer.create_element("Properties").write_inner_content(
                                    |writer| {
                                        for (name, value) in [
                                            ("Last-Modified", modified),
                                            ("Etag", "0x1"),
                                            ("Content-Length", &body.len().to_string()),
                                            ("Content-Type", "application/octet-stream"),
                                        ] {
                                            writer
                                                .create_element(name)
                                                .write_text_content(BytesText::new(value))?;
                                        }
                                        Ok(())
                                    },
                                )?;
                                Ok(())
                            })?;
                    }
                    Ok(())
                })?;
            writer.create_element("NextMarker").write_empty()?;
            Ok(())
        })?;
    Ok(())
}
