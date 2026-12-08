//! Request bodies are streamed to the upstream instead of being buffered:
//! every byte arrives, `max_body_size` is still enforced, retries apply only
//! to bodies small enough to buffer, and a route's `timeout` bounds a long
//! upload instead of `gateway.request_timeout`.
//!
//! The memory bound itself is checked in `streaming_body_memory.rs`, which
//! runs alone so its allocation counter sees no other test.

mod support;

use bytes::Bytes;
use http_body_util::Full;
use std::net::SocketAddr;
use std::time::Duration;
use support::{fingerprint, generated_body, send, spawn_upstream, Gateway, CHUNK};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const ROUTES: &str = r#"
  - {path: /upload, upstream: up, methods: [PUT, POST]}
  - {path: /buffered, upstream: up, methods: [PUT], buffer_request_body: true}
  - {path: /slow, upstream: up, methods: [PUT]}
  - {path: /slow-upload, upstream: up, methods: [PUT], timeout: 10s}
"#;

/// Write `head` and then `body` on a raw connection, concurrently reading the
/// response. Returns the response status. Write errors are ignored: the
/// gateway may answer and close before the client has finished sending.
async fn raw_request(addr: SocketAddr, head: String, body: Vec<Vec<u8>>) -> u16 {
    let stream = TcpStream::connect(addr).await.unwrap();
    let (mut rd, mut wr) = stream.into_split();
    let writer = tokio::spawn(async move {
        if wr.write_all(head.as_bytes()).await.is_err() {
            return;
        }
        for piece in body {
            if wr.write_all(&piece).await.is_err() {
                return;
            }
        }
        let _ = wr.flush().await;
    });

    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    let status = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let n = rd.read(&mut buf).await.unwrap_or(0);
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&buf[..n]);
            if raw.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }
        let text = String::from_utf8_lossy(&raw).into_owned();
        text.split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .unwrap_or_else(|| panic!("no status line in {text:?}"))
    })
    .await
    .expect("gateway answered");
    writer.abort();
    status
}

/// Chunked transfer coding of `pieces` pieces of `size` bytes, then the end.
fn chunked(pieces: usize, size: usize) -> Vec<Vec<u8>> {
    let mut out: Vec<Vec<u8>> = (0..pieces)
        .map(|_| {
            let mut c = format!("{size:x}\r\n").into_bytes();
            c.extend(std::iter::repeat_n(b'z', size));
            c.extend_from_slice(b"\r\n");
            c
        })
        .collect();
    out.push(b"0\r\n\r\n".to_vec());
    out
}

#[tokio::test]
async fn large_chunked_and_sized_bodies_reach_the_upstream_intact() {
    let upstream = spawn_upstream().await;
    let gw = Gateway::start(upstream.addr(), "  max_body_size: 1073741824", ROUTES).await;

    // 64 MiB of unknown length (chunked), then the same with Content-Length.
    let chunks = 1024;
    let total = (chunks * CHUNK) as u64;
    for with_length in [false, true] {
        let mut req = http::Request::put(format!("http://{}/upload", gw.addr));
        if with_length {
            req = req.header(http::header::CONTENT_LENGTH, total);
        }
        let (status, body) = send(req.body(generated_body(chunks)).unwrap()).await;
        assert_eq!(status, 200, "with_length={with_length}: {body}");
        assert_eq!(body, format!("{total} {}", fingerprint(chunks)));
        assert_eq!(upstream.last(), Some((total, fingerprint(chunks))));
    }
    assert_eq!(upstream.hits(), 2);
    gw.stop().await;
}

#[tokio::test]
async fn declared_oversize_body_is_rejected_before_forwarding() {
    let upstream = spawn_upstream().await;
    let gw = Gateway::start(upstream.addr(), "  max_body_size: 65536", ROUTES).await;

    // Only the head is sent: the 413 must come from Content-Length alone.
    let head = format!(
        "PUT /upload HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n",
        10 * 1024 * 1024
    );
    assert_eq!(raw_request(gw.addr, head, Vec::new()).await, 413);
    assert_eq!(upstream.hits(), 0, "nothing forwarded");
    gw.stop().await;
}

#[tokio::test]
async fn chunked_oversize_body_is_aborted_mid_stream() {
    let upstream = spawn_upstream().await;
    let gw = Gateway::start(upstream.addr(), "  max_body_size: 262144", ROUTES).await;

    // 1 MiB chunked against a 256 KiB limit: no length up front, so the
    // gateway starts streaming and aborts when the count passes the limit.
    let head = "PUT /upload HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n";
    let status = raw_request(gw.addr, head.to_string(), chunked(64, 16 * 1024)).await;
    assert_eq!(status, 413);
    assert_eq!(
        upstream.completed(),
        0,
        "the upstream never got a whole body"
    );

    // The gateway is still healthy afterwards.
    let (status, _) = send(
        http::Request::put(format!("http://{}/upload", gw.addr))
            .body(Full::new(Bytes::from_static(b"ok")))
            .unwrap(),
    )
    .await;
    assert_eq!(status, 200);
    gw.stop().await;
}

/// Retry rules: a body small enough to buffer is retried on a retryable
/// status; a streamed body (larger than `request_buffer_size`, or of unknown
/// length) is sent once.
#[tokio::test]
async fn only_buffered_bodies_are_retried() {
    let upstream = spawn_upstream().await;
    let gw = Gateway::start(
        upstream.addr(),
        "  request_buffer_size: 4096\n  max_body_size: 10485760",
        ROUTES,
    )
    .await;
    let url = format!("http://{}/upload", gw.addr);

    // Small, known length: buffered, retried (1 attempt + 3 retries).
    let (status, _) = send(
        http::Request::put(&url)
            .header("x-upstream-status", "503")
            .body(Full::new(Bytes::from(vec![b'a'; 1024])))
            .unwrap(),
    )
    .await;
    assert_eq!(status, 503);
    assert_eq!(upstream.hits(), 4, "small body retried");

    // Larger than request_buffer_size: streamed, sent once.
    let (status, _) = send(
        http::Request::put(&url)
            .header("x-upstream-status", "503")
            .body(Full::new(Bytes::from(vec![b'b'; 64 * 1024])))
            .unwrap(),
    )
    .await;
    assert_eq!(status, 503);
    assert_eq!(upstream.hits(), 5, "large body sent once");

    // Unknown length, however small: streamed, sent once.
    let (status, _) = send(
        http::Request::put(&url)
            .header("x-upstream-status", "503")
            .body(generated_body(1))
            .unwrap(),
    )
    .await;
    assert_eq!(status, 503);
    assert_eq!(upstream.hits(), 6, "chunked body sent once");

    // A route with buffer_request_body: true buffers (and retries) any size.
    let (status, _) = send(
        http::Request::put(format!("http://{}/buffered", gw.addr))
            .header("x-upstream-status", "503")
            .body(Full::new(Bytes::from(vec![b'c'; 64 * 1024])))
            .unwrap(),
    )
    .await;
    assert_eq!(status, 503);
    assert_eq!(upstream.hits(), 10, "buffered route retried");
    gw.stop().await;
}

/// `gateway.request_timeout` bounds an attempt unless the route sets its own
/// `timeout`, which then wins, for buffered and streamed bodies alike.
#[tokio::test]
async fn route_timeout_outlasts_gateway_request_timeout() {
    let upstream = spawn_upstream().await;
    let gw = Gateway::start(
        upstream.addr(),
        "  request_timeout: 1s\n  request_buffer_size: 4096",
        ROUTES,
    )
    .await;

    for (path, expect) in [("/slow", 502), ("/slow-upload", 200)] {
        // Streamed (64 KiB > request_buffer_size): sent once, so a timeout is
        // a single attempt.
        let (status, body) = send(
            http::Request::put(format!("http://{}{path}", gw.addr))
                .header("x-upstream-delay-ms", "2000")
                .body(Full::new(Bytes::from(vec![b'd'; 64 * 1024])))
                .unwrap(),
        )
        .await;
        assert_eq!(status, expect, "{path} streamed: {body}");
    }

    // Buffered: the route timeout bounds each attempt too.
    let (status, body) = send(
        http::Request::put(format!("http://{}/slow-upload", gw.addr))
            .header("x-upstream-delay-ms", "2000")
            .body(Full::new(Bytes::from_static(b"small")))
            .unwrap(),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    gw.stop().await;
}

/// A chunked HTTP/1.1 request that declares and sends a trailer gets it to
/// the upstream: the `Trailer` header is kept and the upstream request goes
/// out chunked so hyper writes the declared field.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn declared_request_trailers_reach_the_upstream() {
    let upstream = spawn_upstream().await;
    let gw = Gateway::start(upstream.addr(), "", ROUTES).await;

    let head = format!(
        "POST /upload HTTP/1.1\r\nHost: {}\r\nTransfer-Encoding: chunked\r\nTrailer: x-checksum\r\n\r\n",
        gw.addr
    );
    let body = b"10\r\nsixteen byte msg\r\n0\r\nx-checksum: c0ffee\r\n\r\n";
    // Written and read on one connection kept open throughout: closing the
    // write side would make the gateway see the client leave.
    let mut conn = TcpStream::connect(gw.addr).await.unwrap();
    conn.write_all(head.as_bytes()).await.unwrap();
    conn.write_all(body).await.unwrap();
    let mut buf = vec![0u8; 4096];
    let n = tokio::time::timeout(Duration::from_secs(10), conn.read(&mut buf))
        .await
        .expect("gateway answered")
        .unwrap();
    let response = String::from_utf8_lossy(&buf[..n]);
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    let trailers = upstream.last_trailers().expect("upstream got the trailers");
    assert_eq!(trailers.get("x-checksum").unwrap(), "c0ffee");
    gw.stop().await;
}
