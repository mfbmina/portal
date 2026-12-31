//! End-to-end startup and graceful SIGTERM shutdown test spawning the real `portal-api` binary.

use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

fn database_url() -> String {
    let raw = std::env::var("SERVICE_DB__URL")
        .or_else(|_| std::env::var("DATABASE_URL"))
        .expect("SERVICE_DB__URL or DATABASE_URL must be set for portal-api serve test");
    if raw.contains("sslmode=") {
        raw
    } else if raw.contains('?') {
        format!("{raw}&sslmode=disable")
    } else {
        format!("{raw}?sslmode=disable")
    }
}

fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    listener.local_addr().expect("local addr").port()
}

async fn http_get_status(port: u16, path: &str) -> Option<u16> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.ok()?;
    let req = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).await.ok()?;
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.ok()?;
    let first_line = String::from_utf8_lossy(&buf).lines().next()?.to_owned();
    first_line.split_whitespace().nth(1)?.parse::<u16>().ok()
}

#[tokio::test]
async fn binary_boots_becomes_ready_and_exits_cleanly_on_sigterm() {
    let port = free_port();
    let valkey_url =
        std::env::var("VALKEY_URL").unwrap_or_else(|_| "redis://127.0.0.1:6379".to_owned());

    let mut child = Command::new(env!("CARGO_BIN_EXE_portal-api"))
        .env("SERVICE_HTTP__HOST", "127.0.0.1")
        .env("SERVICE_HTTP__PORT", port.to_string())
        .env("SERVICE_DB__URL", database_url())
        .env("SERVICE_CACHE__URL", valkey_url)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn portal-api binary");

    let deadline = Instant::now() + Duration::from_secs(15);
    let mut became_ready = false;
    while Instant::now() < deadline {
        if http_get_status(port, "/readyz").await == Some(200) {
            became_ready = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    assert!(became_ready, "portal-api never returned 200 on /readyz");
    assert_eq!(http_get_status(port, "/healthz").await, Some(200));

    let pid = child.id().to_string();
    let kill_status = Command::new("kill")
        .args(["-TERM", &pid])
        .status()
        .expect("send SIGTERM");
    assert!(kill_status.success());

    let exit_deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(st) = child.try_wait().expect("poll child exit") {
            break st;
        }
        assert!(
            Instant::now() < exit_deadline,
            "portal-api did not exit within 10s after SIGTERM"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };

    assert!(
        status.success(),
        "expected clean exit status 0 on SIGTERM, got {status}"
    );
}
