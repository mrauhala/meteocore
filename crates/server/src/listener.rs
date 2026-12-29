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
//! - A connection is closed when a write stays pending with no byte of it
//!   taken for [`WRITE_STALL_TIMEOUT`] ([`WriteStall`]): a response its
//!   client stopped reading, over either protocol. hyper has no write
//!   timeout of its own.
//! - An HTTP/2 connection has at most [`HTTP2_MAX_CONCURRENT_STREAMS`]
//!   requests open at once, which bounds the responses one connection holds
//!   when its peer answers pings but grants its streams no window.
//! - A request body is read within [`BODY_READ_TIMEOUT`] of its head.
//! - At most [`MAX_CONNECTIONS`] connections are open at once; at the cap
//!   the listener stops accepting until one closes.
//!
//! None of the timers runs while a response is being computed, nor while it
//! is written and its client takes it: an HTTP/1 head timer stops once the
//! head is read and starts again only after the response, a client that
//! reads a slow response answers pings, and every byte it takes restarts
//! the write stall timer (see `crates/server/CLAUDE.md`, "Listener").

use std::convert::Infallible;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::{pin, Pin};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::Body;
use axum::extract::{ConnectInfo, Request};
use axum::response::Response;
use http_body::Body as _;
use hyper::body::Incoming;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto;
use hyper_util::service::TowerToHyperService;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpListener;
use tokio::sync::{watch, Semaphore};
use tokio::time::{Instant, Sleep};
use tower::{Service, ServiceExt};
use tower_http::timeout::DeadlineBody;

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

/// How long a write may stay pending with no byte of it taken before the
/// server closes the connection, over HTTP/1 or HTTP/2.
///
/// A write is pending only once the socket's send buffer is full, so once
/// the peer has stopped taking what was already sent: it stopped reading,
/// or lost its link. A client on a poor mobile link stalls for seconds,
/// then takes more, and every byte it takes restarts the timer, so a slow
/// download is never cut however long it takes in all. A minute is nginx's
/// default `send_timeout`, the same bound between two writes of a response
/// to its client. Closing the connection drops the responses it holds,
/// and with them their EDR response budget.
pub(crate) const WRITE_STALL_TIMEOUT: Duration = Duration::from_secs(60);

/// How many requests one HTTP/2 connection may have open at once
/// (`SETTINGS_MAX_CONCURRENT_STREAMS`), below hyper's default of 200.
///
/// hyper has no per-stream send deadline: a peer that answers pings but
/// grants a stream no flow-control window holds that stream's response
/// until the connection closes. This bounds how many responses one
/// connection can hold that way. 100 is the least RFC 9113 §6.5.2
/// recommends, so as not to limit parallelism needlessly, and the default
/// of HAProxy and Apache (nginx: 128). Browsers speak HTTP/2 only over TLS,
/// so they reach this h2c listener through a proxy, and a proxy or client
/// that needs more streams opens another connection.
pub(crate) const HTTP2_MAX_CONCURRENT_STREAMS: u32 = 100;

/// How long a client has to send a request body, counted from its head.
/// A body read past it fails, and its handler answers with an error: axum's
/// extractors 400, `/mcp` 500.
///
/// Only `/mcp` reads request bodies: JSON-RPC messages of a few kB behind
/// its bearer token, which rmcp caps at 4 MiB. Every other route answers
/// without reading one, and hyper then closes a connection whose body it
/// cannot drain at once. A body still arriving a minute after its head is a
/// stalled client, as for [`WRITE_STALL_TIMEOUT`].
pub(crate) const BODY_READ_TIMEOUT: Duration = Duration::from_secs(60);

/// How many connections the listener keeps open at once. At the cap it
/// stops accepting until one closes; new connections wait in the kernel's
/// accept queue meanwhile.
///
/// Half [`crate::fd_limit::MIN_OPEN_FILES`], so on a host at the open-file
/// floor the server warns about, connections take at most half the
/// descriptors and the engines' open files keep the rest. A reverse proxy
/// pools tens of connections and a browser opens six per host, and an idle
/// connection closes after [`HEADER_READ_TIMEOUT`]: the cap is reached by
/// a flood or a client that leaks connections, not by real use.
pub(crate) const MAX_CONNECTIONS: usize = (crate::fd_limit::MIN_OPEN_FILES / 2) as usize;

/// [`MAX_CONNECTIONS`] of the operations listener (`[server] ops_listen`):
/// scrapers and probes hold a few connections, and the public listener's cap
/// already takes half the open-file floor.
pub(crate) const OPS_MAX_CONNECTIONS: usize = 64;

/// How often, at most, the listener warns that it has reached
/// [`MAX_CONNECTIONS`] while it stays there.
const CONNECTION_CAP_WARNING_INTERVAL: Duration = Duration::from_secs(60);

/// The bounds one listener applies to its connections.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ConnectionLimits {
    /// [`HEADER_READ_TIMEOUT`].
    pub(crate) header_read: Duration,
    /// [`HTTP2_KEEP_ALIVE_INTERVAL`].
    pub(crate) http2_keep_alive_interval: Duration,
    /// [`HTTP2_KEEP_ALIVE_TIMEOUT`].
    pub(crate) http2_keep_alive_timeout: Duration,
    /// [`WRITE_STALL_TIMEOUT`].
    pub(crate) write_stall: Duration,
    /// [`HTTP2_MAX_CONCURRENT_STREAMS`].
    pub(crate) http2_max_concurrent_streams: u32,
    /// [`BODY_READ_TIMEOUT`].
    pub(crate) body_read: Duration,
    /// [`MAX_CONNECTIONS`].
    pub(crate) max_connections: usize,
}

impl Default for ConnectionLimits {
    fn default() -> Self {
        Self {
            header_read: HEADER_READ_TIMEOUT,
            http2_keep_alive_interval: HTTP2_KEEP_ALIVE_INTERVAL,
            http2_keep_alive_timeout: HTTP2_KEEP_ALIVE_TIMEOUT,
            write_stall: WRITE_STALL_TIMEOUT,
            http2_max_concurrent_streams: HTTP2_MAX_CONCURRENT_STREAMS,
            body_read: BODY_READ_TIMEOUT,
            max_connections: MAX_CONNECTIONS,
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
        .keep_alive_timeout(limits.http2_keep_alive_timeout)
        .max_concurrent_streams(limits.http2_max_concurrent_streams);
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
    // One permit per open connection, held by its task.
    let connections = Arc::new(Semaphore::new(limits.max_connections));
    let mut warned_at_cap: Option<Instant> = None;

    loop {
        if connections.available_permits() == 0
            && warned_at_cap.is_none_or(|at| at.elapsed() >= CONNECTION_CAP_WARNING_INTERVAL)
        {
            warned_at_cap = Some(Instant::now());
            tracing::warn!(
                max_connections = limits.max_connections,
                "Connection limit reached: new connections wait until one closes"
            );
        }
        let permit = tokio::select! {
            permit = connections.clone().acquire_owned() => match permit {
                Ok(permit) => permit,
                Err(_closed) => break,
            },
            _ = signal_tx.closed() => break,
        };
        let (stream, peer) = tokio::select! {
            // axum's accept loop: a failed accept is logged and retried.
            accepted = axum::serve::Listener::accept(&mut listener) => accepted,
            _ = signal_tx.closed() => break,
        };
        let connection = serve_connection(
            builder.clone(),
            stream,
            peer,
            app.clone(),
            limits,
            signal_tx.clone(),
            close_rx.clone(),
        );
        tokio::spawn(async move {
            connection.await;
            drop(permit);
        });
    }

    drop(close_rx);
    drop(listener);
    close_tx.closed().await;
}

/// Drive one connection until it closes, starting a graceful shutdown when
/// the listener's signal fires. Each request carries `peer`, the
/// connection's remote address, as axum's `ConnectInfo` extension.
async fn serve_connection<I, S>(
    builder: auto::Builder<TokioExecutor>,
    io: I,
    peer: SocketAddr,
    app: S,
    limits: ConnectionLimits,
    signal_tx: watch::Sender<()>,
    close_rx: watch::Receiver<()>,
) where
    I: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    S: Service<Request, Response = Response, Error = Infallible> + Clone + Send + 'static,
    S::Future: Send + 'static,
{
    let body_read = limits.body_read;
    let service =
        TowerToHyperService::new(app.map_request(move |mut request: Request<Incoming>| {
            request.extensions_mut().insert(ConnectInfo(peer));
            request.map(|body| request_body(body, body_read))
        }));
    let io = TokioIo::new(WriteStall::new(
        ProtocolDeadline::new(io, limits.header_read),
        limits.write_stall,
    ));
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

/// A request's body for the router: one that is not empty must be read
/// within `timeout` from now, its head having just been read
/// ([`BODY_READ_TIMEOUT`]). Reading it later fails.
fn request_body(body: Incoming, timeout: Duration) -> Body {
    if body.is_end_stream() {
        Body::new(body)
    } else {
        Body::new(DeadlineBody::new(timeout, body))
    }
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

/// A connection whose writes must make progress.
///
/// A write the socket does not take starts a timer, and a write that takes
/// any byte stops it. A write still pending when the timer runs out fails,
/// and hyper closes the connection. The timer runs only while a write is
/// pending: a connection that is idle, or computing a response, writes
/// nothing, and hyper's own timers bound it. Reads pass straight through,
/// and so do flushes and shutdowns, which a TCP stream answers at once.
struct WriteStall<I> {
    io: I,
    timeout: Duration,
    /// Made at the first pending write, and reset at each later stall.
    timer: Option<Pin<Box<Sleep>>>,
    /// Whether the last write was pending, so that the timer is running.
    stalled: bool,
}

impl<I> WriteStall<I> {
    fn new(io: I, timeout: Duration) -> Self {
        Self {
            io,
            timeout,
            timer: None,
            stalled: false,
        }
    }

    /// Pass on a write's outcome. A write that took bytes, or failed, stops
    /// the timer; a pending one starts it if it is not running, and fails
    /// once it has run out.
    fn check(
        &mut self,
        cx: &mut Context<'_>,
        write: Poll<io::Result<usize>>,
    ) -> Poll<io::Result<usize>> {
        if write.is_ready() {
            self.stalled = false;
            return write;
        }
        if !self.stalled {
            self.stalled = true;
            let deadline = Instant::now() + self.timeout;
            match self.timer.as_mut() {
                Some(timer) => timer.as_mut().reset(deadline),
                None => self.timer = Some(Box::pin(tokio::time::sleep_until(deadline))),
            }
        }
        match self.timer.as_mut().map(|timer| timer.as_mut().poll(cx)) {
            Some(Poll::Ready(())) => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "no write progress within the write stall timeout",
            ))),
            _ => Poll::Pending,
        }
    }
}

impl<I: AsyncRead + Unpin> AsyncRead for WriteStall<I> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_read(cx, buf)
    }
}

impl<I: AsyncWrite + Unpin> AsyncWrite for WriteStall<I> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let write = Pin::new(&mut this.io).poll_write(cx, buf);
        this.check(cx, write)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let write = Pin::new(&mut this.io).poll_write_vectored(cx, bufs);
        this.check(cx, write)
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

    use axum::routing::{get, post};
    use axum::Router;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
    use tokio::net::TcpStream;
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

    /// The size of `/big`'s body: many times what an in-memory connection
    /// buffers.
    const BIG: usize = 1 << 20;

    /// How much an in-memory connection buffers each way, as a socket's
    /// send and receive buffers do.
    const PIPE: usize = 16 * 1024;

    fn app() -> Router {
        Router::new()
            .route("/", get(|| async { "ok" }))
            .route(
                "/slow",
                get(|| async {
                    tokio::time::sleep(SLOW).await;
                    "slow answer"
                }),
            )
            .route("/big", get(|| async { vec![b'x'; BIG] }))
            .route(
                "/echo",
                post(|body: axum::body::Bytes| async move { body.len().to_string() }),
            )
    }

    struct Server {
        addr: SocketAddr,
        stop: oneshot::Sender<()>,
        task: JoinHandle<()>,
    }

    async fn start(limits: ConnectionLimits) -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, stopped) = oneshot::channel();
        let task = tokio::spawn(serve(listener, app(), limits, async {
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
            ..ConnectionLimits::default()
        }
    }

    /// Serve one in-memory connection as `serve` serves an accepted one.
    /// Returns the client's end and the connection's task, which ends when
    /// the server closes the connection.
    fn connect_in_memory(limits: ConnectionLimits) -> (DuplexStream, JoinHandle<()>) {
        let (client, server) = tokio::io::duplex(PIPE);
        let (signal_tx, signal_rx) = watch::channel(());
        let (_close_tx, close_rx) = watch::channel(());
        let task = tokio::spawn(async move {
            // Dropping the receiver would shut the connection down.
            let _signal_rx = signal_rx;
            let peer = SocketAddr::from(([127, 0, 0, 1], 1));
            serve_connection(
                builder(limits),
                server,
                peer,
                app(),
                limits,
                signal_tx,
                close_rx,
            )
            .await;
        });
        (client, task)
    }

    /// Wait for the server to close an in-memory connection, and check that
    /// it did so no sooner than `after` from now, and within twice that.
    async fn closed_after(connection: JoinHandle<()>, after: Duration) {
        let started = Instant::now();
        tokio::time::timeout(after * 2, connection)
            .await
            .expect("the server kept the connection open")
            .unwrap();
        let elapsed = started.elapsed();
        assert!(
            elapsed >= after,
            "closed after {elapsed:?}, before {after:?}"
        );
    }

    /// An HTTP/2 frame (RFC 9113 §4.1).
    fn h2_frame(kind: u8, flags: u8, stream: u32, payload: &[u8]) -> Vec<u8> {
        let mut frame = u32::try_from(payload.len()).unwrap().to_be_bytes()[1..].to_vec();
        frame.extend_from_slice(&[kind, flags]);
        frame.extend_from_slice(&stream.to_be_bytes());
        frame.extend_from_slice(payload);
        frame
    }

    /// A client's connection preface with empty SETTINGS (RFC 9113 §3.4).
    fn h2_preface() -> Vec<u8> {
        let mut bytes = H2_PREFACE.to_vec();
        bytes.extend(h2_frame(0x4, 0, 0, &[]));
        bytes
    }

    /// A GET of `path` on stream 1: one HEADERS frame ending the stream,
    /// its fields in HPACK (RFC 7541): `:method GET` and `:scheme http`
    /// from the static table, `:path` and `:authority` as literals.
    fn h2_get(path: &str) -> Vec<u8> {
        let mut fields = vec![0x82, 0x86, 0x04, u8::try_from(path.len()).unwrap()];
        fields.extend_from_slice(path.as_bytes());
        fields.extend_from_slice(&[0x01, 9]);
        fields.extend_from_slice(b"localhost");
        h2_frame(0x1, 0x1 | 0x4, 1, &fields)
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

    /// A client that stops reading a large response: once the connection's
    /// buffers are full the server's write stays pending, and the
    /// connection closes after the write stall timeout instead of holding
    /// the rest of the response for as long as the client stays connected.
    #[tokio::test(start_paused = true)]
    async fn an_http1_response_the_client_stops_reading_is_closed_after_the_write_stall() {
        let limits = ConnectionLimits::default();
        let (mut client, connection) = connect_in_memory(limits);
        client
            .write_all(b"GET /big HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        closed_after(connection, limits.write_stall).await;

        let mut read = Vec::new();
        client.read_to_end(&mut read).await.unwrap();
        assert!(read.starts_with(b"HTTP/1.1 200"));
        assert!(read.len() < BIG, "{} bytes delivered", read.len());
    }

    /// The same over HTTP/2: the client never reads past its preface, so
    /// the server's frames fill the connection long before the stream's
    /// flow-control window runs out. Pings, which would close it too, are
    /// off.
    #[tokio::test(start_paused = true)]
    async fn an_http2_response_the_client_stops_reading_is_closed_after_the_write_stall() {
        let limits = ConnectionLimits {
            http2_keep_alive_interval: Duration::from_secs(3600),
            http2_keep_alive_timeout: Duration::from_secs(3600),
            ..ConnectionLimits::default()
        };
        let (mut client, connection) = connect_in_memory(limits);
        let mut request = h2_preface();
        request.extend(h2_get("/big"));
        client.write_all(&request).await.unwrap();
        closed_after(connection, limits.write_stall).await;
    }

    /// A client that reads slowly but never stops gets the whole response,
    /// though delivering it takes many times the write stall timeout: each
    /// read, just inside the timeout, lets the server write again.
    #[tokio::test(start_paused = true)]
    async fn a_slow_but_progressing_reader_gets_the_whole_response() {
        let limits = ConnectionLimits::default();
        let (mut client, connection) = connect_in_memory(limits);
        client
            .write_all(b"GET /big HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let started = Instant::now();
        let mut read = Vec::new();
        let mut buf = vec![0u8; PIPE];
        loop {
            tokio::time::sleep(limits.write_stall - Duration::from_secs(1)).await;
            let n = client.read(&mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            read.extend_from_slice(&buf[..n]);
        }
        assert!(started.elapsed() > limits.write_stall * 10);
        connection.await.unwrap();

        let head_end = read.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
        assert!(read.starts_with(b"HTTP/1.1 200"));
        assert_eq!(read.len() - head_end, BIG);
    }

    /// The server's SETTINGS, its first frame (RFC 9113 §3.4), carry the
    /// cap on concurrent streams.
    #[tokio::test]
    async fn http2_connections_advertise_the_max_concurrent_streams() {
        let (mut client, _connection) = connect_in_memory(ConnectionLimits::default());
        client.write_all(&h2_preface()).await.unwrap();
        let mut head = [0u8; 9];
        client.read_exact(&mut head).await.unwrap();
        assert_eq!(head[3], 0x4, "the first frame is not SETTINGS");
        let mut settings = vec![0u8; u32::from_be_bytes([0, head[0], head[1], head[2]]) as usize];
        client.read_exact(&mut settings).await.unwrap();
        // Six bytes each: a 16-bit identifier, a 32-bit value (§6.5.1).
        let max_concurrent_streams = settings
            .as_chunks::<6>()
            .0
            .iter()
            .find(|setting| setting[..2] == [0, 0x3])
            .map(|setting| u32::from_be_bytes([setting[2], setting[3], setting[4], setting[5]]));
        assert_eq!(max_concurrent_streams, Some(HTTP2_MAX_CONCURRENT_STREAMS));
    }

    /// A request body that stops arriving fails the body read timeout after
    /// its head, and the request is answered.
    #[tokio::test(start_paused = true)]
    async fn a_request_body_that_stops_arriving_fails_after_the_body_read_timeout() {
        let limits = ConnectionLimits::default();
        let (mut client, connection) = connect_in_memory(limits);
        client
            .write_all(b"POST /echo HTTP/1.1\r\nHost: localhost\r\nContent-Length: 10\r\n\r\nhalf")
            .await
            .unwrap();
        closed_after(connection, limits.body_read).await;

        let mut read = Vec::new();
        client.read_to_end(&mut read).await.unwrap();
        let read = String::from_utf8(read).unwrap();
        assert!(read.starts_with("HTTP/1.1 400"), "{read}");
    }

    /// A body sent slowly, but whole within the body read timeout, is read
    /// whole.
    #[tokio::test(start_paused = true)]
    async fn a_request_body_sent_slowly_within_the_body_read_timeout_is_read() {
        let limits = ConnectionLimits::default();
        let (mut client, connection) = connect_in_memory(limits);
        client
            .write_all(
                b"POST /echo HTTP/1.1\r\nHost: localhost\r\nContent-Length: 10\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
        for _ in 0..10 {
            tokio::time::sleep(limits.body_read / 11).await;
            client.write_all(b"x").await.unwrap();
        }
        let mut read = Vec::new();
        client.read_to_end(&mut read).await.unwrap();
        let read = String::from_utf8(read).unwrap();
        assert!(read.starts_with("HTTP/1.1 200"), "{read}");
        assert!(read.ends_with("\r\n\r\n10"), "{read}");
        connection.await.unwrap();
    }

    /// At the connection cap the listener stops accepting: a second
    /// connection is served only once the first has closed.
    #[tokio::test]
    async fn at_the_connection_cap_a_new_connection_waits_for_one_to_close() {
        let server = start(ConnectionLimits {
            max_connections: 1,
            ..ConnectionLimits::default()
        })
        .await;
        let mut first = TcpStream::connect(server.addr).await.unwrap();
        first
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        let mut buf = [0u8; 1024];
        let n = tokio::time::timeout(BOUND, first.read(&mut buf))
            .await
            .expect("no response")
            .unwrap();
        assert!(buf[..n].starts_with(b"HTTP/1.1 200"));

        let mut second = TcpStream::connect(server.addr).await.unwrap();
        second
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let waited = tokio::time::timeout(Duration::from_millis(300), second.read(&mut buf)).await;
        assert!(waited.is_err(), "a connection past the cap was served");

        drop(first);
        let read = String::from_utf8(read_until_closed(&mut second).await).unwrap();
        assert!(read.starts_with("HTTP/1.1 200"), "{read}");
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
