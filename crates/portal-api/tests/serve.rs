//! End-to-end startup and graceful SIGTERM shutdown test spawning the real `portal-api` binary.

use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    listener.local_addr().expect("local addr").port()
}

fn write_temp_manifest(name: &str, contents: &str) -> PathBuf {
    let path =
        std::env::temp_dir().join(format!("portal-serve-{name}-{}.yaml", std::process::id()));
    std::fs::write(&path, contents).expect("write temp gateway manifest");
    path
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
async fn binary_boots_dbless_with_yaml_manifest_and_exits_cleanly_on_sigterm() {
    let port = free_port();
    let manifest = write_temp_manifest(
        "valid",
        "services:\n  - name: foo\n    url: http://127.0.0.1:9002\nrules:\n  - name: all\n    service: foo\n",
    );

    let mut child = Command::new(env!("CARGO_BIN_EXE_portal-api"))
        .env("SERVICE_HTTP__HOST", "127.0.0.1")
        .env("SERVICE_HTTP__PORT", port.to_string())
        .env("SERVICE_GATEWAY__CONFIG_PATH", &manifest)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn portal-api binary");

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut became_ready = false;
    while Instant::now() < deadline {
        if http_get_status(port, "/readyz").await == Some(200) {
            became_ready = true;
            break;
        }
        if child.try_wait().expect("poll child during boot").is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    assert!(
        became_ready,
        "portal-api never returned 200 on /readyz with valid YAML manifest"
    );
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

    let _ = std::fs::remove_file(&manifest);
    assert!(
        status.success(),
        "expected clean exit status 0 on SIGTERM, got {status}"
    );
}

#[test]
fn binary_fails_fast_when_gateway_manifest_is_invalid() {
    let port = free_port();
    let invalid = write_temp_manifest(
        "invalid",
        "services:\n  - name: foo\n    url: http://127.0.0.1:9002\nrules:\n  - name: bad\n    service: unknown\n",
    );

    let output = Command::new(env!("CARGO_BIN_EXE_portal-api"))
        .env("SERVICE_HTTP__HOST", "127.0.0.1")
        .env("SERVICE_HTTP__PORT", port.to_string())
        .env("SERVICE_GATEWAY__CONFIG_PATH", &invalid)
        .output()
        .expect("run portal-api binary");

    let _ = std::fs::remove_file(&invalid);
    assert!(
        !output.status.success(),
        "expected non-zero exit when gateway YAML is invalid"
    );
}
