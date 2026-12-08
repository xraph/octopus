//! FARP push registration the way a forge service does it (forge
//! `extensions/discovery` v1.15): `POST /_farp/v1/register` with only the
//! instance, then the gateway fetches the service's `/_farp/manifest` (a farp
//! 1.3.1 manifest, protocol version "1.3.1") and its OpenAPI document, and
//! builds the routes. Forge never sends heartbeats, so everything here has to
//! work without one.
//!
//! The fake service is a few lines of raw HTTP on a fixed port so the test can
//! stop it and bring it back on the same address, as a hot-reloading service
//! does.

use octopus_runtime::ServerBuilder;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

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

/// One raw HTTP/1.1 request; returns the status code and the body.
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

/// The manifest farp 1.3.1's `ServiceNode` serves for a forge service, as
/// captured from `farp/discovery` (fields and nulls included). No route
/// table: the gateway reads the routes from the OpenAPI schema.
fn forge_manifest(addr: SocketAddr, instance_id: &str) -> String {
    serde_json::json!({
        "auth": {"schemes": null},
        "capabilities": ["openapi"],
        "checksum": "",
        "endpoints": {"health": "/_farp/health", "openapi": "/openapi.json"},
        "instance": {"address": addr.to_string(), "started_at": 1_796_686_150, "status": "healthy"},
        "instance_id": instance_id,
        "routes_checksum": "43f69f4fa303d848a45309b69f07a9c08213354803693b6956a27d1d97975b42",
        "routing": {"strategy": "service"},
        "schemas": [{
            "content_type": "application/json",
            "hash": "0cbd3aaa1aa83efb62ecd0911f0c4789fe1463dac42317892647858f460f8371",
            "location": {"type": "http", "url": format!("http://{addr}/_farp/schemas/openapi")},
            "size": 0,
            "spec_version": "3.1.0",
            "type": "openapi"
        }],
        "service_name": "billing",
        "service_version": "1.4.0",
        "updated_at": 1_796_686_150,
        "version": "1.3.1",
        "webhook": {"retry": {"initial_delay": "", "max_attempts": 0, "max_delay": "", "multiplier": 0}}
    })
    .to_string()
}

/// A forge-like service: serves its FARP manifest, the OpenAPI document for
/// `paths`, and answers `GET <path>` with `<tag>:<path>`.
struct FakeService {
    addr: SocketAddr,
    task: JoinHandle<()>,
}

impl FakeService {
    async fn start(addr: SocketAddr, instance_id: &str, tag: &str, paths: &[&str]) -> Self {
        let listener = bind_retrying(addr).await;
        let manifest = Arc::new(forge_manifest(addr, instance_id));
        let ops: serde_json::Map<String, serde_json::Value> = paths
            .iter()
            .map(|p| {
                (
                    (*p).to_string(),
                    serde_json::json!({"get": {"summary": "op"}}),
                )
            })
            .collect();
        let openapi = Arc::new(
            serde_json::json!({
                "openapi": "3.1.0",
                "info": {"title": "billing", "version": "1.4.0"},
                "paths": ops
            })
            .to_string(),
        );
        let tag = Arc::new(tag.to_string());
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let (manifest, openapi, tag) = (
                    Arc::clone(&manifest),
                    Arc::clone(&openapi),
                    Arc::clone(&tag),
                );
                tokio::spawn(async move {
                    serve_one(stream, &manifest, &openapi, &tag).await;
                });
            }
        });
        wait_for(addr).await;
        Self { addr, task }
    }

    /// Stop accepting; the port is free again once this returns.
    async fn stop(self) {
        self.task.abort();
        let _ = self.task.await;
        for _ in 0..100 {
            if TcpStream::connect(self.addr).await.is_err() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("{} still accepting after stop", self.addr);
    }
}

async fn bind_retrying(addr: SocketAddr) -> TcpListener {
    for _ in 0..100 {
        if let Ok(l) = TcpListener::bind(addr).await {
            return l;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("could not bind {addr}");
}

async fn serve_one(mut stream: TcpStream, manifest: &str, openapi: &str, tag: &str) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
    let head = String::from_utf8_lossy(&buf).into_owned();
    let mut parts = head.split_whitespace();
    let (method, target) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    // The proxy may send the absolute form (`http://host:port/path`).
    let target = target
        .strip_prefix("http://")
        .map_or(target, |rest| rest.find('/').map_or("/", |i| &rest[i..]));
    let path = target.split('?').next().unwrap_or("");
    let (status, body) = match (method, path) {
        ("GET", "/_farp/manifest") => ("200 OK", manifest.to_string()),
        ("GET", "/_farp/schemas/openapi" | "/openapi.json") => ("200 OK", openapi.to_string()),
        ("GET", "/_farp/health") => ("200 OK", r#"{"status":"healthy"}"#.to_string()),
        ("GET", p) => ("200 OK", format!("{tag}:{p}")),
        _ => ("404 Not Found", String::new()),
    };
    let res = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(res.as_bytes()).await;
    let _ = stream.shutdown().await;
}

/// The push body forge sends: the instance only, metadata as
/// `enrichInstanceFromManifest` fills it.
fn forge_push(instance_id: &str, addr: SocketAddr) -> String {
    let base = format!("http://{addr}");
    serde_json::json!({
        "instance": {
            "id": instance_id,
            "service_name": "billing",
            "service_version": "1.4.0",
            "address": addr.ip().to_string(),
            "port": addr.port(),
            "tags": ["api"],
            "metadata": {
                "farp.enabled": "true",
                "farp.manifest": format!("{base}/_farp/manifest"),
                "farp.health": "/_farp/health",
                "farp.health.url": format!("{base}/_farp/health"),
                "farp.openapi": format!("{base}/openapi.json"),
                "farp.openapi.path": "/openapi.json",
                "farp.capabilities": "openapi"
            }
        }
    })
    .to_string()
}

/// Poll until `GET path` through the gateway answers `want`.
async fn eventually(gateway: SocketAddr, path: &str, want: u16) -> String {
    let mut last = (0, String::new());
    for _ in 0..150 {
        last = send(gateway, "GET", path, None).await;
        if last.0 == want {
            return last.1;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("GET {path}: wanted {want}, last got {} {}", last.0, last.1);
}

#[tokio::test]
async fn forge_push_registers_restarts_and_deregisters() {
    let gateway = free_port();
    let yaml = format!(
        r#"
gateway:
  listen: "{gateway}"
  shutdown_timeout: 1s
  pre_stop_delay: 0s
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

    let svc_addr = free_port();
    let instance = "billing-7f9c";

    // First start: one route.
    let svc = FakeService::start(svc_addr, instance, "v1", &["/invoices"]).await;
    let (status, body) = send(
        gateway,
        "POST",
        "/_farp/v1/register",
        Some(&forge_push(instance, svc_addr)),
    )
    .await;
    assert!(status == 200 || status == 201, "register: {status} {body}");
    assert!(body.contains(r#""schemas_applied":1"#), "{body}");
    let body = eventually(gateway, "/billing/invoices", 200).await;
    assert_eq!(body, "v1:/invoices");

    // The upstream goes away: the route stays, requests fail upstream-side.
    svc.stop().await;
    let (status, _) = send(gateway, "GET", "/billing/invoices", None).await;
    assert!(
        (500..=504).contains(&status),
        "a down upstream answers 5xx, got {status}"
    );

    // Restart with the same instance id and different routes. The push
    // replaces the old routes with the new ones.
    let svc = FakeService::start(svc_addr, instance, "v2", &["/invoices", "/payments"]).await;
    let (status, body) = send(
        gateway,
        "POST",
        "/_farp/v1/register",
        Some(&forge_push(instance, svc_addr)),
    )
    .await;
    assert!(
        status == 200 || status == 201,
        "re-register: {status} {body}"
    );
    assert_eq!(
        eventually(gateway, "/billing/payments", 200).await,
        "v2:/payments"
    );
    assert_eq!(
        eventually(gateway, "/billing/invoices", 200).await,
        "v2:/invoices"
    );

    // A third start drops /invoices.
    svc.stop().await;
    let svc = FakeService::start(svc_addr, instance, "v3", &["/payments"]).await;
    let (status, body) = send(
        gateway,
        "POST",
        "/_farp/v1/register",
        Some(&forge_push(instance, svc_addr)),
    )
    .await;
    assert!(
        status == 200 || status == 201,
        "re-register: {status} {body}"
    );
    assert_eq!(
        eventually(gateway, "/billing/payments", 200).await,
        "v3:/payments"
    );
    eventually(gateway, "/billing/invoices", 404).await;

    // Deregister by id, as forge does on shutdown.
    let (status, body) = send(
        gateway,
        "DELETE",
        &format!("/_farp/v1/deregister/{instance}"),
        None,
    )
    .await;
    assert_eq!(status, 200, "deregister: {body}");
    eventually(gateway, "/billing/payments", 404).await;
    svc.stop().await;

    shutdown.trigger();
    tokio::time::timeout(Duration::from_secs(10), run)
        .await
        .expect("server stops after shutdown")
        .unwrap()
        .unwrap();
}

/// Forge pushes once and stops retrying on a 2xx. When the service's FARP
/// endpoints are not answering yet at that moment, the gateway has to pick
/// the routes up on its own once they do, without a heartbeat.
#[tokio::test]
async fn forge_push_before_the_service_answers_converges_without_heartbeat() {
    let gateway = free_port();
    let yaml = format!(
        r#"
gateway:
  listen: "{gateway}"
  shutdown_timeout: 1s
  pre_stop_delay: 0s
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

    let svc_addr = free_port();
    let instance = "billing-late";
    let (status, body) = send(
        gateway,
        "POST",
        "/_farp/v1/register",
        Some(&forge_push(instance, svc_addr)),
    )
    .await;
    assert!(status == 200 || status == 201, "register: {status} {body}");

    let svc = FakeService::start(svc_addr, instance, "late", &["/invoices"]).await;
    assert_eq!(
        eventually(gateway, "/billing/invoices", 200).await,
        "late:/invoices"
    );
    svc.stop().await;

    shutdown.trigger();
    tokio::time::timeout(Duration::from_secs(10), run)
        .await
        .expect("server stops after shutdown")
        .unwrap()
        .unwrap();
}
