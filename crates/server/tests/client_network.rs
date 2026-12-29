//! `[server] log_client_network` (#995) on the running server: the request
//! log names the client's network, never its address, and only when asked.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

struct Killed(Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The `request` log line of one `GET /robots.txt` that sends an
/// `X-Forwarded-For`, by a server with `settings`.
fn request_line(settings: &str) -> serde_json::Value {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.toml");
    let toml = format!("[server]\nhost = \"127.0.0.1\"\nport = 0\n{settings}\n");
    std::fs::write(&config, toml).unwrap();
    let mut server = Killed(
        Command::new(env!("CARGO_BIN_EXE_server"))
            .arg("--config")
            .arg(&config)
            .env("RUST_LOG", "info")
            .env("LOG_FORMAT", "json")
            .env_remove("BASE_URL")
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let stdout = server.0.stdout.take().unwrap();
    let (lines_tx, lines) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            let _ = lines_tx.send(line);
        }
    });
    let wait_for = |found: &dyn Fn(&str) -> bool| loop {
        let line = lines.recv_timeout(Duration::from_secs(60)).unwrap();
        if found(&line) {
            return line;
        }
    };
    let base = wait_for(&|line| line.contains("Base URL: http://"));
    let (_, rest) = base.split_once("Base URL: http://").unwrap();
    let address = rest.split('"').next().unwrap().to_string();
    wait_for(&|line| line.contains("Serving HTTP on"));

    let mut stream = TcpStream::connect(&address).unwrap();
    write!(
        stream,
        "GET /robots.txt HTTP/1.1\r\nHost: {address}\r\n\
         X-Forwarded-For: 198.51.100.9, 203.0.113.77\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    stream.read_to_end(&mut Vec::new()).unwrap();
    let line = wait_for(&|line| line.contains("/robots.txt"));
    assert!(!line.contains("203.0.113.77") && !line.contains("198.51.100"));
    assert!(!line.contains("127.0.0.1"), "{line}");
    serde_json::from_str(&line).unwrap()
}

#[test]
fn the_client_network_is_logged_only_when_asked() {
    assert_eq!(request_line("").get("client_network"), None);
    // The peer: no proxy is trusted.
    let peer = request_line("log_client_network = true");
    assert_eq!(peer["client_network"], "127.0.0.0/24");
    let proxied = request_line("log_client_network = true\ntrust_proxy_headers = \"x-forwarded\"");
    assert_eq!(proxied["client_network"], "203.0.113.0/24");
}
