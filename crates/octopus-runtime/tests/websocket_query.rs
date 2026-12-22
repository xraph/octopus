//! A WebSocket upgrade reaches the upstream with the query string the client
//! sent.

mod support;

use std::sync::{Arc, Mutex};
use std::time::Duration;
use support::Gateway;
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

// tungstenite fixes the handshake callback's error type.
#[allow(clippy::result_large_err)]
#[tokio::test]
async fn the_upstream_gets_the_query_string() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let record = Arc::clone(&seen);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let record = Arc::clone(&record);
            let _ = tokio_tungstenite::accept_hdr_async(stream, |req: &Request, resp: Response| {
                record.lock().unwrap().push(req.uri().to_string());
                Ok(resp)
            })
            .await;
        }
    });

    let gw = Gateway::start(
        addr,
        "",
        "  - {path: /ws, methods: [GET], upstream: up}\n  - {path: /api/ws, methods: [GET], upstream: up, strip_prefix: /api}\n  - {path: /strip, methods: [GET], upstream: up, strip_prefix: /strip}",
    )
    .await;
    for path in [
        "/ws?room=a%20b&since=1",
        "/api/ws?room=c",
        "/ws",
        "/strip",
        "/strip?room=d",
    ] {
        tokio::time::timeout(
            Duration::from_secs(5),
            tokio_tungstenite::connect_async(format!("ws://{}{path}", gw.addr)),
        )
        .await
        .expect("a handshake within 5s")
        .unwrap();
    }
    assert_eq!(
        *seen.lock().unwrap(),
        [
            "/ws?room=a%20b&since=1",
            "/ws?room=c",
            "/ws",
            "/",
            "/?room=d"
        ]
    );
    gw.stop().await;
}
