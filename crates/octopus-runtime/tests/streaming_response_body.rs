//! Upstream response bodies stream to the client.
//!
//! Each test runs a real gateway (from YAML) in front of the mock upstream in
//! `support`, which generates large response bodies on request; the client
//! drains and fingerprints what arrives, so nothing here holds a body whole.

mod support;

use bytes::Bytes;
use http_body_util::Full;
use support::{download, fingerprint, spawn_upstream, Gateway, CHUNK};

const ROUTES: &str = r#"  - path: /download
    methods: [GET]
    upstream: up
  - path: /retry
    methods: [GET]
    upstream: up
"#;

fn get(gw: &Gateway, path: &str, headers: &[(&str, &str)]) -> http::Request<Full<Bytes>> {
    let mut builder = http::Request::builder()
        .method(http::Method::GET)
        .uri(format!("http://{}{path}", gw.addr));
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    builder.body(Full::new(Bytes::new())).unwrap()
}

/// Large downloads, chunked and with `Content-Length`, arrive whole and in
/// order through the default chain (compression on, client accepting gzip:
/// a binary download is not compressed, so it streams).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn large_downloads_reach_the_client_intact() {
    let upstream = spawn_upstream().await;
    let gw = Gateway::start(upstream.addr(), "", ROUTES).await;
    let chunks = 1024; // 64 MiB

    for sized in [false, true] {
        let mut headers = vec![
            ("x-upstream-respond-chunks", "1024"),
            ("accept-encoding", "gzip, br"),
        ];
        if sized {
            headers.push(("x-upstream-respond-sized", "1"));
        }
        let got = download(get(&gw, "/download", &headers)).await;
        assert_eq!(got.status, 200, "sized={sized}");
        assert!(!got.truncated, "sized={sized}");
        assert_eq!(got.bytes, (chunks * CHUNK) as u64, "sized={sized}");
        assert_eq!(got.fingerprint, fingerprint(chunks), "sized={sized}");
        assert!(
            got.headers.get(http::header::CONTENT_ENCODING).is_none(),
            "binary content is passed through, not compressed"
        );
        if sized {
            assert_eq!(
                got.headers
                    .get(http::header::CONTENT_LENGTH)
                    .and_then(|v| v.to_str().ok()),
                Some((chunks * CHUNK).to_string().as_str()),
                "the upstream's Content-Length is passed on"
            );
        }
    }
    gw.stop().await;
}

/// A response the compression middleware compresses still gets its whole
/// body read and compressed: the middleware needs it, so it is buffered.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn compressible_response_is_still_compressed() {
    let upstream = spawn_upstream().await;
    let gw = Gateway::start(upstream.addr(), "", ROUTES).await;

    let got = download(get(
        &gw,
        "/download",
        &[
            ("x-upstream-respond-chunks", "4"),
            ("x-upstream-content-type", "application/json"),
            ("accept-encoding", "gzip"),
        ],
    ))
    .await;
    assert_eq!(got.status, 200);
    assert_eq!(
        got.headers
            .get(http::header::CONTENT_ENCODING)
            .and_then(|v| v.to_str().ok()),
        Some("gzip")
    );
    assert!(got.bytes > 0 && got.bytes < (4 * CHUNK) as u64);

    // The same response to a client that accepts no encoding streams as is.
    let got = download(get(
        &gw,
        "/download",
        &[
            ("x-upstream-respond-chunks", "4"),
            ("x-upstream-content-type", "application/json"),
        ],
    ))
    .await;
    assert!(got.headers.get(http::header::CONTENT_ENCODING).is_none());
    assert_eq!(got.fingerprint, fingerprint(4));
    gw.stop().await;
}

/// `stream_response_bodies: false` buffers every response, as before; the
/// client gets the same bytes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn buffering_can_be_turned_back_on() {
    let upstream = spawn_upstream().await;
    let gw = Gateway::start(upstream.addr(), "  stream_response_bodies: false", ROUTES).await;

    let got = download(get(
        &gw,
        "/download",
        &[("x-upstream-respond-chunks", "64")],
    ))
    .await;
    assert_eq!(got.status, 200);
    assert_eq!(got.bytes, (64 * CHUNK) as u64);
    assert_eq!(got.fingerprint, fingerprint(64));
    gw.stop().await;
}

/// A retried attempt's body is dropped unread; the client gets the last
/// attempt's response, body intact.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn retried_responses_are_dropped_and_the_last_one_streams() {
    let upstream = spawn_upstream().await;
    let gw = Gateway::start(upstream.addr(), "", ROUTES).await;

    // GET is retryable and 503 is a retryable status: 1 attempt + 3 retries.
    let got = download(get(
        &gw,
        "/retry",
        &[
            ("x-upstream-status", "503"),
            ("x-upstream-respond-chunks", "64"),
        ],
    ))
    .await;
    assert_eq!(got.status, 503);
    assert_eq!(upstream.hits(), 4);
    assert!(!got.truncated);
    assert_eq!(got.fingerprint, fingerprint(64));
    gw.stop().await;
}
