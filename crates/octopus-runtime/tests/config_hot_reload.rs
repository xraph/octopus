//! Config hot-reload through `ServerBuilder::config_paths`: editing the file
//! swaps the config's routes and upstreams, and leaves routes a FARP service
//! registered in place.

use octopus_runtime::ServerBuilder;
use std::net::SocketAddr;
use std::path::Path;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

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

async fn send(addr: SocketAddr, method: &str, target: &str, body: Option<&str>) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let mut req = format!("{method} {target} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n");
    let body = body.unwrap_or("");
    if !body.is_empty() || matches!(method, "POST" | "PUT") {
        req.push_str("Content-Type: application/json\r\n");
        req.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    req.push_str("\r\n");
    req.push_str(body);
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut raw))
        .await
        .expect("response within 10s")
        .unwrap();
    let text = String::from_utf8_lossy(&raw).into_owned();
    let status = text
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| panic!("no status line in {text:?}"));
    let body = text
        .split_once("\r\n\r\n")
        .map(|(_, b)| b.to_string())
        .unwrap_or_default();
    (status, body)
}

async fn eventually(gateway: SocketAddr, path: &str, want: u16) -> String {
    let mut last = (0, String::new());
    for _ in 0..100 {
        last = send(gateway, "GET", path, None).await;
        if last.0 == want {
            return last.1;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("GET {path}: wanted {want}, last got {} {}", last.0, last.1);
}

fn config_yaml(gateway: SocketAddr, backend: SocketAddr, upstream: &str, route: &str) -> String {
    format!(
        r#"
gateway:
  listen: "{gateway}"
  shutdown_timeout: 1s
  pre_stop_delay: 0s
farp:
  enabled: true
upstreams:
  - name: {upstream}
    instances:
      - {{id: {upstream}-0, host: "127.0.0.1", port: {port}}}
routes:
  - path: {route}
    methods: [GET]
    upstream: {upstream}
"#,
        port = backend.port()
    )
}

/// Write `contents` so the watcher sees a new mtime even on filesystems with
/// one-second granularity.
async fn rewrite(file: &Path, contents: &str) {
    tokio::time::sleep(Duration::from_millis(1100)).await;
    std::fs::write(file, contents).unwrap();
}

#[tokio::test]
async fn editing_the_config_file_swaps_config_routes_and_keeps_farp_routes() {
    let backend = MockServer::start().await;
    for (route, body) in [("/one", "one"), ("/two", "two"), ("/invoices", "invoices")] {
        Mock::given(method("GET"))
            .and(path(route))
            .respond_with(ResponseTemplate::new(200).set_body_string(body))
            .mount(&backend)
            .await;
    }
    let backend_addr = *backend.address();

    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("config.yaml");
    let gateway = free_port();
    std::fs::write(&file, config_yaml(gateway, backend_addr, "first", "/one")).unwrap();

    let cfg = octopus_config::load_config(&file, true).unwrap();
    let server = ServerBuilder::new()
        .config(cfg)
        .config_paths(vec![file.clone()])
        .config_reload_interval(Duration::from_millis(100))
        .enable_plugins(false)
        .build()
        .await
        .unwrap();
    let shutdown = server.shutdown_signal();
    let run = tokio::spawn(async move { server.run().await });
    wait_for(gateway).await;

    assert_eq!(eventually(gateway, "/one", 200).await, "one");

    // A FARP service registers its own route with an inline route table.
    let mut manifest = octopus_farp::SchemaManifest::new("billing", "1.0.0", "billing-1");
    manifest.version = "1.3.1".to_string();
    manifest.endpoints.health = format!("{}/health", backend.uri());
    manifest.set_route_table(vec![serde_json::from_value(serde_json::json!({
        "path": "/invoices",
        "methods": ["GET"],
        "protocol": "rest"
    }))
    .unwrap()]);
    let push = serde_json::json!({
        "instance": {
            "id": "billing-1",
            "service_name": "billing",
            "address": "127.0.0.1",
            "port": backend_addr.port()
        },
        "manifest": manifest
    })
    .to_string();
    let (status, body) = send(gateway, "POST", "/_farp/v1/register", Some(&push)).await;
    assert_eq!(status, 201, "register: {body}");
    assert_eq!(
        eventually(gateway, "/billing/invoices", 200).await,
        "invoices"
    );

    // Swap the route and rename the upstream.
    rewrite(&file, &config_yaml(gateway, backend_addr, "second", "/two")).await;
    assert_eq!(eventually(gateway, "/two", 200).await, "two");
    eventually(gateway, "/one", 404).await;

    // The FARP route is still there.
    assert_eq!(
        send(gateway, "GET", "/billing/invoices", None).await,
        (200, "invoices".to_string())
    );

    // An invalid edit keeps the running config.
    rewrite(&file, "gateway: [broken").await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(send(gateway, "GET", "/two", None).await.0, 200);

    shutdown.trigger();
    tokio::time::timeout(Duration::from_secs(10), run)
        .await
        .expect("server stops after shutdown")
        .unwrap()
        .unwrap();
}
