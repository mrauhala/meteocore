//! The public listener: hyper's HTTP/1 and HTTP/2 server, run with a timer
//! so that a connection's lifetime is bounded by what its client does.
//!
//! `axum::serve` builds hyper-util's connection builder with no timer, and
//! hyper then leaves every timeout off: a connection could wait for its
//! request head, or sit idle between requests, for as long as its client
//! kept it open, holding its buffers and any response already written to it.
//! This module serves the same router the same way, HTTP/1 and HTTP/2 (h2c
//! by prior knowledge) side by side, upgrades and graceful shutdown
//! included, with these bounds:
//!
//! - The first bytes of a connection, which choose HTTP/1 or HTTP/2, arrive
//!   within [`HEADER_READ_TIMEOUT`] of the accept ([`ProtocolDeadline`]).
//!   hyper-util reads them before hyper's own timers start.
//! - An HTTP/1 request head is read within [`HEADER_READ_TIMEOUT`]. hyper
//!   runs that timer from the moment it waits for a head, so the same bound
//!   closes a keep-alive connection idle that long between requests.
//! - An HTTP/2 connection is pinged once nothing has been read from it for
//!   [`HTTP2_KEEP_ALIVE_INTERVAL`], and closed when a ping goes unanswered
//!   for [`HTTP2_KEEP_ALIVE_TIMEOUT`], which also ends a connection whose
//!   peer has stopped reading the socket.
//!
//! None of these runs while a response is being computed or written: an
//! HTTP/1 head timer stops once the head is read and starts again only after
//! the response, and a client that reads a slow response answers pings. A
//! response that a connected client stops reading is not bounded here:
//! hyper has no write timeout (see `crates/server/CLAUDE.md`, "Listener").

use std::convert::Infallible;
use std::future::Future;
use std::io;
use std::pin::{pin, Pin};
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::Body;
use axum::extract::Request;
use axum::response::Response;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto;
use hyper_util::service::TowerToHyperService;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::time::Sleep;
use tower::{Service, ServiceExt};

/// How long a client has to send a request head over HTTP/1, and to send
/// the first bytes of a connection (which choose HTTP/1 or HTTP/2). hyper
/// runs one timer for both the head and the wait for the next request on a
/// keep-alive connection, so this is also how long an idle HTTP/1
/// connection stays open.
///
/// Longer than the time common reverse proxies keep an idle upstream
/// connection by default (60 s for nginx and cloud load balancers, 90 s for
/// Go-based proxies such as Traefik, 2 min for Caddy), so a proxy in front
/// closes its own idle connections first and never reuses one this server
/// has just closed. It does not limit how long a request takes
/// to answer, nor how long its response takes to deliver.
pub(crate) const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(130);

/// How long an HTTP/2 connection goes with nothing read from it before the
/// server pings it. Requests and request bodies count as reads; a pong
/// does too, so a connection that answers is pinged once per interval.
pub(crate) const HTTP2_KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(30);

/// How long the server waits for an HTTP/2 ping to be answered before it
/// closes the connection. A client's HTTP/2 stack answers a ping without
/// its application's involvement, whatever its streams are waiting on, so
/// this ends only a peer that has stopped answering, or stopped reading the
/// socket so that the ping cannot reach it.
pub(crate) const HTTP2_KEEP_ALIVE_TIMEOUT: Duration = Duration::from_secs(30);

/// The bounds one listener applies to its connections.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ConnectionLimits {
    /// [`HEADER_READ_TIMEOUT`].
    pub(crate) header_read: Duration,
    /// [`HTTP2_KEEP_ALIVE_INTERVAL`].
    pub(crate) http2_keep_alive_interval: Duration,
    /// [`HTTP2_KEEP_ALIVE_TIMEOUT`].
    pub(crate) http2_keep_alive_timeout: Duration,
}

impl Default for ConnectionLimits {
    fn default() -> Self {
        Self {
            header_read: HEADER_READ_TIMEOUT,
            http2_keep_alive_interval: HTTP2_KEEP_ALIVE_INTERVAL,
            http2_keep_alive_timeout: HTTP2_KEEP_ALIVE_TIMEOUT,
        }
    }
}

/// The connection builder: hyper-util's HTTP/1 + HTTP/2 auto-detection, as
/// `axum::serve` builds it, with a timer for both protocols and the limits.
fn builder(limits: ConnectionLimits) -> auto::Builder<TokioExecutor> {
    let mut builder = auto::Builder::new(TokioExecutor::new());
    builder
        .http1()
        .timer(TokioTimer::new())
        .header_read_timeout(limits.header_read);
    builder
        .http2()
        .timer(TokioTimer::new())
        .keep_alive_interval(limits.http2_keep_alive_interval)
        .keep_alive_timeout(limits.http2_keep_alive_timeout);
    builder
}

/// Serve `app` on `listener` until `signal` resolves, then stop accepting,
/// let every open connection finish its requests in flight
/// (`graceful_shutdown`) and return once all of them have closed: what
/// `axum::serve(..).with_graceful_shutdown(signal)` does, with
/// [`ConnectionLimits`] applied to every connection.
pub(crate) async fn serve<S, F>(
    mut listener: TcpListener,
    app: S,
    limits: ConnectionLimits,
    signal: F,
) where
    S: Service<Request, Response = Response, Error = Infallible> + Clone + Send + 'static,
    S::Future: Send + 'static,
    F: Future<Output = ()> + Send + 'static,
{
    let builder = builder(limits);

    // Dropping the receiver tells every connection task to shut down.
    let (signal_tx, signal_rx) = watch::channel(());
    tokio::spawn(async move {
        signal.await;
        drop(signal_rx);
    });
    // Each connection task holds a receiver; `closed()` resolves when the
    // last one has finished.
    let (close_tx, close_rx) = watch::channel(());

    loop {
        let stream = tokio::select! {
            // axum's accept loop: a failed accept is logged and retried.
            (stream, _addr) = axum::serve::Listener::accept(&mut listener) => stream,
            _ = signal_tx.closed() => break,
        };
        let service = TowerToHyperService::new(
            app.clone()
                .map_request(|request: Request<hyper::body::Incoming>| request.map(Body::new)),
        );
        tokio::spawn(serve_connection(
            builder.clone(),
            stream,
            service,
            limits.header_read,
            signal_tx.clone(),
            close_rx.clone(),
        ));
    }

    drop(close_rx);
    drop(listener);
    close_tx.closed().await;
}

/// Drive one connection until it closes, starting a graceful shutdown when
/// the listener's signal fires.
async fn serve_connection<S>(
    builder: auto::Builder<TokioExecutor>,
    stream: TcpStream,
    service: TowerToHyperService<S>,
    header_read: Duration,
    signal_tx: watch::Sender<()>,
    close_rx: watch::Receiver<()>,
) where
    S: Service<Request<hyper::body::Incoming>, Response = Response, Error = Infallible>
        + Clone
        + Send
        + 'static,
    S::Future: Send + 'static,
{
    let io = TokioIo::new(ProtocolDeadline::new(stream, header_read));
    let mut conn = pin!(builder.serve_connection_with_upgrades(io, service));
    let mut shutdown = pin!(signal_tx.closed());
    let mut shutting_down = false;
    loop {
        tokio::select! {
            result = conn.as_mut() => {
                if let Err(e) = result {
                    tracing::trace!("connection closed: {e:#}");
                }
                break;
            }
            () = &mut shutdown, if !shutting_down => {
                shutting_down = true;
                conn.as_mut().graceful_shutdown();
            }
        }
    }
    drop(close_rx);
}

/// The HTTP/2 connection preface (RFC 9113 §3.4), whose first bytes tell
/// hyper-util an HTTP/2 connection from an HTTP/1 one.
const H2_PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

/// A connection whose first bytes must arrive by a deadline.
///
/// hyper-util reads a connection's first bytes itself, to choose HTTP/1 or
/// HTTP/2, before hyper's timers start: until a byte differs from the
/// HTTP/2 preface (HTTP/1) or the preface is complete (HTTP/2), a read
/// still pending at the deadline fails, and the connection closes. After
/// that every read and write passes straight through, and hyper's own
/// bounds take over.
struct ProtocolDeadline<I> {
    io: I,
    /// Running until the protocol is chosen, `None` after.
    deadline: Option<Pin<Box<Sleep>>>,
    /// How many bytes of [`H2_PREFACE`] the connection has matched.
    matched: usize,
}

impl<I> ProtocolDeadline<I> {
    fn new(io: I, timeout: Duration) -> Self {
        Self {
            io,
            deadline: Some(Box::pin(tokio::time::sleep(timeout))),
            matched: 0,
        }
    }

    /// Account for `bytes` just read; stop the deadline once they choose
    /// the protocol, or at the end of the stream.
    fn observe(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            self.deadline = None;
            return;
        }
        for &byte in bytes {
            if byte != H2_PREFACE[self.matched] {
                self.deadline = None;
                return;
            }
            self.matched += 1;
            if self.matched == H2_PREFACE.len() {
                self.deadline = None;
                return;
            }
        }
    }
}

impl<I: AsyncRead + Unpin> AsyncRead for ProtocolDeadline<I> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.deadline.is_none() {
            return Pin::new(&mut this.io).poll_read(cx, buf);
        }
        let before = buf.filled().len();
        match Pin::new(&mut this.io).poll_read(cx, buf) {
            Poll::Ready(Ok(())) => {
                this.observe(&buf.filled()[before..]);
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
            Poll::Pending => match this.deadline.as_mut().map(|d| d.as_mut().poll(cx)) {
                Some(Poll::Ready(())) => Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "no request within the header read timeout",
                ))),
                _ => Poll::Pending,
            },
        }
    }
}

impl<I: AsyncWrite + Unpin> AsyncWrite for ProtocolDeadline<I> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().io).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().io).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use axum::routing::get;
    use axum::Router;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::oneshot;
    use tokio::task::JoinHandle;

    use super::*;

    /// The longest any test waits for something that should happen within
    /// a fraction of it.
    const BOUND: Duration = Duration::from_secs(3);

    /// How long `/slow` takes to answer.
    const SLOW: Duration = Duration::from_millis(700);

    /// Limits a test does not exercise: longer than the test runs.
    const UNUSED: Duration = Duration::from_secs(60);

    struct Server {
        addr: SocketAddr,
        stop: oneshot::Sender<()>,
        task: JoinHandle<()>,
    }

    async fn start(limits: ConnectionLimits) -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route("/", get(|| async { "ok" })).route(
            "/slow",
            get(|| async {
                tokio::time::sleep(SLOW).await;
                "slow answer"
            }),
        );
        let (stop, stopped) = oneshot::channel();
        let task = tokio::spawn(serve(listener, app, limits, async {
            let _ = stopped.await;
        }));
        Server { addr, stop, task }
    }

    fn limits(
        header_read: Duration,
        ping_interval: Duration,
        ping_timeout: Duration,
    ) -> ConnectionLimits {
        ConnectionLimits {
            header_read,
            http2_keep_alive_interval: ping_interval,
            http2_keep_alive_timeout: ping_timeout,
        }
    }

    /// Read until the server closes the connection; panics if it is still
    /// open after [`BOUND`]. Returns what was read.
    async fn read_until_closed(stream: &mut TcpStream) -> Vec<u8> {
        let mut read = Vec::new();
        let closed = tokio::time::timeout(BOUND, async {
            let mut buf = [0u8; 4096];
            loop {
                match stream.read(&mut buf).await {
                    Ok(0) | Err(_) => return,
                    Ok(n) => read.extend_from_slice(&buf[..n]),
                }
            }
        })
        .await;
        assert!(closed.is_ok(), "the server kept the connection open");
        read
    }

    /// Connect, send `bytes` and wait for the server to close the
    /// connection under a short header read timeout.
    async fn closed_after_sending(bytes: &[u8]) {
        let server = start(limits(Duration::from_millis(200), UNUSED, UNUSED)).await;
        let mut stream = TcpStream::connect(server.addr).await.unwrap();
        stream.write_all(bytes).await.unwrap();
        read_until_closed(&mut stream).await;
    }

    #[tokio::test]
    async fn a_connection_that_sends_nothing_is_closed_after_the_header_read_timeout() {
        closed_after_sending(b"").await;
    }

    #[tokio::test]
    async fn a_connection_that_stops_inside_the_http2_preface_is_closed() {
        closed_after_sending(&H2_PREFACE[..16]).await;
    }

    #[tokio::test]
    async fn a_partial_http1_request_head_is_closed_after_the_header_read_timeout() {
        closed_after_sending(b"GET / HTTP/1.1\r\nHost: localhost\r\n").await;
    }

    #[tokio::test]
    async fn an_idle_http1_keep_alive_connection_is_closed() {
        let server = start(limits(Duration::from_millis(200), UNUSED, UNUSED)).await;
        let mut stream = TcpStream::connect(server.addr).await.unwrap();
        stream
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        let read = String::from_utf8(read_until_closed(&mut stream).await).unwrap();
        assert!(read.starts_with("HTTP/1.1 200"), "{read}");
        assert!(read.ends_with("ok"), "{read}");
    }

    /// The preface is complete, so the protocol is chosen, but the peer
    /// answers nothing after it: no settings, no pong.
    #[tokio::test]
    async fn an_http2_connection_whose_peer_stops_answering_is_closed() {
        let server = start(limits(
            UNUSED,
            Duration::from_millis(100),
            Duration::from_millis(200),
        ))
        .await;
        let mut stream = TcpStream::connect(server.addr).await.unwrap();
        stream.write_all(H2_PREFACE).await.unwrap();
        read_until_closed(&mut stream).await;
    }

    /// The head timer stops once the head is read: a response computed for
    /// longer than the header read timeout is delivered whole.
    #[tokio::test]
    async fn an_http1_response_slower_than_the_header_read_timeout_is_delivered() {
        let server = start(limits(Duration::from_millis(100), UNUSED, UNUSED)).await;
        let mut stream = TcpStream::connect(server.addr).await.unwrap();
        stream
            .write_all(b"GET /slow HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let read = String::from_utf8(read_until_closed(&mut stream).await).unwrap();
        assert!(read.starts_with("HTTP/1.1 200"), "{read}");
        assert!(read.ends_with("slow answer"), "{read}");
    }

    /// A client that answers pings keeps its connection through a response
    /// computed for several ping intervals and timeouts.
    #[tokio::test]
    async fn an_http2_response_slower_than_the_ping_timeout_is_delivered() {
        use http_body_util::{BodyExt, Empty};

        let server = start(limits(
            Duration::from_millis(100),
            Duration::from_millis(100),
            Duration::from_millis(200),
        ))
        .await;
        let stream = TcpStream::connect(server.addr).await.unwrap();
        let (mut sender, conn) = hyper::client::conn::http2::handshake::<
            _,
            _,
            Empty<axum::body::Bytes>,
        >(TokioExecutor::new(), TokioIo::new(stream))
        .await
        .unwrap();
        tokio::spawn(conn);
        let request = axum::http::Request::get(format!("http://{}/slow", server.addr))
            .body(Empty::new())
            .unwrap();
        let response = tokio::time::timeout(BOUND, sender.send_request(request))
            .await
            .expect("no response")
            .unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(response.version(), axum::http::Version::HTTP_2);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&body[..], b"slow answer");
    }

    /// Graceful shutdown closes an idle keep-alive connection, so the
    /// listener returns without waiting for its header read timeout.
    #[tokio::test]
    async fn shutdown_closes_idle_connections_and_returns() {
        let server = start(limits(UNUSED, UNUSED, UNUSED)).await;
        let mut stream = TcpStream::connect(server.addr).await.unwrap();
        stream
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        let mut buf = [0u8; 1024];
        let n = tokio::time::timeout(BOUND, stream.read(&mut buf))
            .await
            .expect("no response")
            .unwrap();
        assert!(buf[..n].starts_with(b"HTTP/1.1 200"));

        server.stop.send(()).unwrap();
        tokio::time::timeout(BOUND, server.task)
            .await
            .expect("the listener did not return")
            .unwrap();
        read_until_closed(&mut stream).await;
    }
}
