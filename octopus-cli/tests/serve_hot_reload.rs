//! `octopus serve --config <file>` picks up edits to the file without a
//! restart.

use std::net::SocketAddr;
use std::process::{Child, Command, Stdio};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// Kills the gateway when the test ends, pass or fail.
struct Gateway(Child);

impl Drop for Gateway {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn free_port() -> SocketAddr {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
}

async fn get(addr: SocketAddr, target: &str) -> Option<(u16, String)> {
    let mut stream = TcpStream::connect(addr).await.ok()?;
    let req = format!("GET {target} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).await.ok()?;
    let mut raw = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut raw))
        .await
        .ok()?
        .ok()?;
    let text = String::from_utf8_lossy(&raw).into_owned();
    let status = text.split_whitespace().nth(1)?.parse().ok()?;
    let body = text.split_once("\r\n\r\n").map(|(_, b)| b.to_string())?;
    Some((status, body))
}

async fn eventually(addr: SocketAddr, target: &str, want: u16, gateway: &mut Gateway) -> String {
    let mut last = None;
    // The default poll interval is 5s; allow a few rounds.
    for _ in 0..200 {
        if let Ok(Some(status)) = gateway.0.try_wait() {
            panic!("octopus exited early: {status}");
        }
        last = get(addr, target).await;
        if let Some((status, body)) = &last {
            if *status == want {
                return body.clone();
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("GET {target}: wanted {want}, last got {last:?}");
}

fn config_yaml(gateway: SocketAddr, backend: SocketAddr, route: &str) -> String {
    format!(
        r#"
gateway:
  listen: "{gateway}"
  shutdown_timeout: 1s
  pre_stop_delay: 0s
upstreams:
  - name: backend
    instances:
      - {{id: backend-0, host: "127.0.0.1", port: {port}}}
routes:
  - path: {route}
    methods: [GET]
    upstream: backend
"#,
        port = backend.port()
    )
}

#[tokio::test]
async fn serve_reloads_the_config_file_when_it_changes() {
    let backend = MockServer::start().await;
    for (route, body) in [("/one", "one"), ("/two", "two")] {
        Mock::given(method("GET"))
            .and(path(route))
            .respond_with(ResponseTemplate::new(200).set_body_string(body))
            .mount(&backend)
            .await;
    }

    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("config.yaml");
    let addr = free_port();
    std::fs::write(&file, config_yaml(addr, *backend.address(), "/one")).unwrap();

    let mut gateway = Gateway(
        Command::new(env!("CARGO_BIN_EXE_octopus"))
            .arg("serve")
            .arg("--config")
            .arg(&file)
            .arg("--log-level")
            .arg("warn")
            .current_dir(dir.path())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start octopus"),
    );

    assert_eq!(eventually(addr, "/one", 200, &mut gateway).await, "one");

    // Past the 1s mtime granularity of some filesystems.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    std::fs::write(&file, config_yaml(addr, *backend.address(), "/two")).unwrap();

    assert_eq!(eventually(addr, "/two", 200, &mut gateway).await, "two");
    eventually(addr, "/one", 404, &mut gateway).await;
}
