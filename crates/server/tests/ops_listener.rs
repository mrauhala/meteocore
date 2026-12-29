//! `[server] ops_listen` (#586) on the running server: `/metrics` moves to
//! the operations address and `/health` answers on both. Unset, both stay on
//! the public port.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

/// A server process, killed when dropped.
struct Server {
    child: Child,
    public: SocketAddr,
    ops: Option<SocketAddr>,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The address between `before` and `after` on a log line.
fn address(line: &str, before: &str, after: &str) -> Option<SocketAddr> {
    let (_, rest) = line.split_once(before)?;
    rest.split(after).next()?.trim().parse().ok()
}

impl Server {
    /// Start the binary on ports the system picks, read from its log.
    fn start(settings: &str, args: &[&str]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        let toml = format!("[server]\nhost = \"127.0.0.1\"\nport = 0\n{settings}\n");
        std::fs::write(&config, toml).unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_server"))
            .arg("--config")
            .arg(&config)
            .args(args)
            .env("RUST_LOG", "info")
            .env("NO_COLOR", "1")
            .env_remove("LOG_FORMAT")
            .env_remove("BASE_URL")
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (lines_tx, lines) = mpsc::channel();
        // Reads until the process ends, so its log never fills the pipe.
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let _ = lines_tx.send(line);
            }
        });
        let mut server = Self {
            child,
            public: SocketAddr::from(([127, 0, 0, 1], 0)),
            ops: None,
        };
        loop {
            let line = lines
                .recv_timeout(Duration::from_secs(60))
                .expect("the server logs that it serves");
            if let Some(public) = address(&line, "Base URL: http://", " ") {
                server.public = public;
            }
            if let Some(ops) = address(&line, "Serving /metrics and /health on ", ",") {
                server.ops = Some(ops);
            }
            if line.contains("Serving HTTP on") {
                assert_ne!(server.public.port(), 0, "no base URL logged");
                return server;
            }
        }
    }
}

/// The status, head and body of `GET path`.
fn get(to: SocketAddr, path: &str) -> (u16, String, String) {
    let mut stream = TcpStream::connect(to).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: {to}\r\nOrigin: https://other.example\r\n\
         Connection: close\r\n\r\n"
    )
    .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let (head, body) = response.split_once("\r\n\r\n").unwrap();
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    (status, head.to_ascii_lowercase(), body.to_string())
}

fn assert_moved(server: &Server) {
    let ops = server.ops.expect("an operations address is logged");
    let (status, head, body) = get(ops, "/metrics");
    assert_eq!(status, 200);
    assert!(body.contains("# TYPE render_semaphore_total gauge"));
    // No page on another site may read it through a browser.
    assert!(!head.contains("access-control-allow-origin"), "{head}");
    assert_eq!(get(server.public, "/metrics").0, 404);
    for address in [ops, server.public] {
        assert_eq!(get(address, "/health").0, 200, "{address}");
    }
    // The operations port serves nothing else, the admin routes included.
    for path in ["/", "/collections", "/admin/cache-plan"] {
        assert_eq!(get(ops, path).0, 404, "{path}");
    }
    assert_eq!(get(server.public, "/admin/cache-plan").0, 403);
    let landing = get(server.public, "/?f=json").2;
    assert!(landing.contains("/health"), "{landing}");
    assert!(!landing.contains("/metrics"), "{landing}");
}

#[test]
fn ops_listen_moves_metrics_off_the_public_port() {
    assert_moved(&Server::start("ops_listen = \"127.0.0.1:0\"", &[]));
}

#[test]
fn the_flag_wins_over_the_config() {
    // An address of the documentation range, which no host can bind.
    assert_moved(&Server::start(
        "ops_listen = \"192.0.2.1:9000\"",
        &["--ops-listen", "127.0.0.1:0"],
    ));
}

#[test]
fn without_it_metrics_stay_on_the_public_port() {
    let server = Server::start("", &[]);
    assert_eq!(server.ops, None);
    assert_eq!(get(server.public, "/metrics").0, 200);
    assert_eq!(get(server.public, "/health").0, 200);
    assert!(get(server.public, "/?f=json").2.contains("/metrics"));
}
