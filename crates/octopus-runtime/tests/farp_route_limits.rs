//! Per-route limits a FARP service declares in its route table: an upload
//! route with its own `max_body_size` and `timeout` gets them, buffered or
//! streamed, and a neighbouring route keeps the gateway defaults.

use octopus_runtime::ServerBuilder;
use std::net::SocketAddr;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// The gateway's own cap and timeout.
const GATEWAY_MAX_BODY: usize = 1024;
/// What the upload route declares.
const ROUTE_MAX_BODY: usize = 64 * 1024;
/// Under the route cap, over the gateway's.
const MID_BODY: usize = 16 * 1024;

fn free_port() -> SocketAddr {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
}

async fn wait_for(addr: SocketAddr) {
    for _ in 0..100 {
        if TcpStream::connect(addr).await.is_ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("{addr} never started accepting");
}

/// A raw HTTP/1.1 request. `chunked` sends the body without a
/// Content-Length, so the gateway streams it.
async fn send(addr: SocketAddr, method: &str, target: &str, body: &[u8], chunked: bool) -> u16 {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let mut head =
        format!("{method} {target} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n");
    head.push_str("Content-Type: application/json\r\n");
    if chunked {
        head.push_str("Transfer-Encoding: chunked\r\n\r\n");
    } else {
        head.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
    }
    stream.write_all(head.as_bytes()).await.unwrap();
    if chunked {
        for chunk in body.chunks(4096) {
            let frame = format!("{:x}\r\n", chunk.len());
            // The gateway may answer 413 and close mid-upload.
            if stream.write_all(frame.as_bytes()).await.is_err()
                || stream.write_all(chunk).await.is_err()
                || stream.write_all(b"\r\n").await.is_err()
            {
                break;
            }
        }
        let _ = stream.write_all(b"0\r\n\r\n").await;
    } else {
        let _ = stream.write_all(body).await;
    }
    let mut raw = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(15), stream.read_to_end(&mut raw)).await;
    let text = String::from_utf8_lossy(&raw).into_owned();
    text.split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| panic!("no status line in {text:?}"))
}

#[tokio::test]
async fn farp_route_limits_apply_to_their_route_only() {
    let backend = MockServer::start().await;
    for route in ["/uploads", "/notes"] {
        Mock::given(method("POST"))
            .and(path(route))
            .respond_with(ResponseTemplate::new(200).set_body_string("ok"))
            .mount(&backend)
            .await;
    }
    // Slower than the gateway's request_timeout, faster than the upload
    // route's own timeout.
    for route in ["/uploads/slow", "/notes/slow"] {
        Mock::given(method("POST"))
            .and(path(route))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string("slow")
                    .set_delay(Duration::from_millis(1500)),
            )
            .mount(&backend)
            .await;
    }
    let backend_addr = *backend.address();

    let gateway = free_port();
    let yaml = format!(
        r#"
gateway:
  listen: "{gateway}"
  shutdown_timeout: 1s
  pre_stop_delay: 0s
  request_timeout: 1s
  max_body_size: {GATEWAY_MAX_BODY}
  request_buffer_size: 512
farp:
  enabled: true
"#
    );
    let cfg = octopus_config::load_str(&yaml, octopus_config::ConfigFormat::Yaml).unwrap();
    let server = ServerBuilder::new()
        .config(cfg)
        .enable_plugins(false)
        .build()
        .await
        .unwrap();
    let shutdown = server.shutdown_signal();
    let run = tokio::spawn(async move { server.run().await });
    wait_for(gateway).await;

    let mut manifest = octopus_farp::SchemaManifest::new("files", "1.0.0", "files-1");
    manifest.version = "1.3.1".to_string();
    manifest.endpoints.health = format!("{}/health", backend.uri());
    manifest.set_route_entries(
        serde_json::from_value(serde_json::json!([
            {"path": "/uploads", "methods": ["POST"], "protocol": "rest",
             "timeout": "5s", "max_body_size": ROUTE_MAX_BODY},
            {"path": "/uploads/slow", "methods": ["POST"], "protocol": "rest",
             "timeout": "5s", "max_body_size": ROUTE_MAX_BODY},
            {"path": "/notes", "methods": ["POST"], "protocol": "rest"},
            {"path": "/notes/slow", "methods": ["POST"], "protocol": "rest"}
        ]))
        .unwrap(),
    );
    let push = serde_json::json!({
        "instance": {"id": "files-1", "service_name": "files",
                     "address": "127.0.0.1", "port": backend_addr.port()},
        "manifest": manifest
    })
    .to_string();
    assert_eq!(
        send(
            gateway,
            "POST",
            "/_farp/v1/register",
            push.as_bytes(),
            false
        )
        .await,
        201
    );

    let mid = vec![b'x'; MID_BODY];
    let over = vec![b'x'; ROUTE_MAX_BODY + 1];
    for chunked in [false, true] {
        // The upload route takes a body over the gateway cap, up to its own.
        assert_eq!(
            send(gateway, "POST", "/files/uploads", &mid, chunked).await,
            200,
            "upload under the route cap (chunked: {chunked})"
        );
        assert_eq!(
            send(gateway, "POST", "/files/uploads", &over, chunked).await,
            413,
            "upload over the route cap (chunked: {chunked})"
        );
        // Its neighbour keeps the gateway cap.
        assert_eq!(
            send(gateway, "POST", "/files/notes", &mid, chunked).await,
            413,
            "neighbour over the gateway cap (chunked: {chunked})"
        );
    }

    // The upload route waits out a slow upstream; the neighbour times out.
    assert_eq!(
        send(gateway, "POST", "/files/uploads/slow", b"{}", false).await,
        200
    );
    let status = send(gateway, "POST", "/files/notes/slow", b"{}", false).await;
    assert!(
        status == 504 || status == 502,
        "neighbour past the gateway timeout answers 502/504, got {status}"
    );

    shutdown.trigger();
    tokio::time::timeout(Duration::from_secs(10), run)
        .await
        .expect("server stops after shutdown")
        .unwrap()
        .unwrap();
}
