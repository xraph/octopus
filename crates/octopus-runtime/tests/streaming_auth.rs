//! WebSocket, SSE and gRPC requests pass the same checks as any other request
//! before the gateway contacts the upstream, and still stream once they do.
//!
//! Each test runs a real gateway (from YAML) with `auth.global_enforce` and an
//! API key provider, in front of one upstream that speaks all three protocols
//! and counts what reaches it.

mod support;

use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use http::{header, HeaderMap, Method, StatusCode};
use http_body_util::combinators::UnsyncBoxBody;
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::body::{Frame, Incoming};
use hyper_util::rt::{TokioExecutor, TokioIo};
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use support::Gateway;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, Notify};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;

const KEY: &str = "good-key";
const ORIGIN: &str = "https://app.example";
const ALL: [Kind; 3] = [Kind::WebSocket, Kind::Sse, Kind::Grpc];

/// Routes for every kind, and the policy that protects them.
const CONFIG: &str = r#"  - {path: /ws, methods: [GET, POST, OPTIONS], upstream: up}
  - {path: /events, methods: [GET, POST], upstream: up}
  - {path: /pkg.Echo/Chat, methods: [POST], upstream: up}
  - {path: /json, methods: [GET], upstream: up}
  - {path: /limited/ws, methods: [GET], upstream: up, rate_limit: {requests_per_window: 1, window_size: 1h}}
  - {path: /limited/events, methods: [GET], upstream: up, rate_limit: {requests_per_window: 1, window_size: 1h}}
  - {path: /limited.Echo/Chat, methods: [POST], upstream: up, rate_limit: {requests_per_window: 1, window_size: 1h}}
  - {path: /staff/ws, methods: [GET], upstream: up, require_roles: [admin]}
  - {path: /staff/events, methods: [GET], upstream: up, require_roles: [admin]}
  - {path: /staff.Echo/Chat, methods: [POST], upstream: up, require_roles: [admin]}
auth_providers:
  keys:
    type: api_key
    header_name: X-API-Key
    keys:
      - {key: good-key, name: tester}
auth:
  default_provider: keys
  global_enforce: true
cors:
  allowed_origins: ["https://app.example"]
  allow_credentials: true
"#;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    WebSocket,
    Sse,
    Grpc,
}

/// The upstream: counts requests, and holds back the second SSE event until
/// the test releases it.
#[derive(Clone, Default)]
struct Upstream {
    hits: Arc<AtomicUsize>,
    release: Arc<Notify>,
}

impl Upstream {
    async fn spawn() -> (Self, SocketAddr) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let up = Self::default();
        let state = up.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let state = state.clone();
                tokio::spawn(async move {
                    let service = hyper::service::service_fn(move |req| {
                        let state = state.clone();
                        async move { Ok::<_, Infallible>(state.serve(req)) }
                    });
                    let _ = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new())
                        .serve_connection_with_upgrades(TokioIo::new(stream), service)
                        .await;
                });
            }
        });
        (up, addr)
    }

    fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }

    fn serve(
        &self,
        mut req: http::Request<Incoming>,
    ) -> http::Response<UnsyncBoxBody<Bytes, Infallible>> {
        self.hits.fetch_add(1, Ordering::SeqCst);
        if octopus_protocols::is_websocket_upgrade(&req) {
            let resp = octopus_protocols::build_upgrade_response(&req).unwrap();
            let on_upgrade = hyper::upgrade::on(&mut req);
            tokio::spawn(async move {
                let io = TokioIo::new(on_upgrade.await.unwrap());
                let mut ws = tokio_tungstenite::WebSocketStream::from_raw_socket(
                    io,
                    tokio_tungstenite::tungstenite::protocol::Role::Server,
                    None,
                )
                .await;
                while let Some(Ok(msg)) = ws.next().await {
                    if msg.is_text() && ws.send(msg).await.is_err() {
                        break;
                    }
                }
            });
            return resp.map(BodyExt::boxed_unsync);
        }
        if req.uri().path().ends_with("/Chat") {
            // Echo each data frame as it arrives, then the trailers.
            let frames = futures::stream::unfold(Some(req.into_body()), |body| async move {
                let mut body = body?;
                match body.frame().await {
                    Some(Ok(frame)) => {
                        let data = frame.into_data().unwrap_or_default();
                        Some((Ok(Frame::data(data)), Some(body)))
                    }
                    Some(Err(_)) => None,
                    None => {
                        let mut trailers = http::HeaderMap::new();
                        trailers.insert("grpc-status", http::HeaderValue::from_static("0"));
                        Some((Ok(Frame::trailers(trailers)), None))
                    }
                }
            });
            return http::Response::builder()
                .header(header::CONTENT_TYPE, "application/grpc")
                .body(StreamBody::new(frames).boxed_unsync())
                .unwrap();
        }
        if req.uri().path() == "/json" {
            return http::Response::builder()
                .header(header::CONTENT_TYPE, "application/json")
                .body(Full::new(Bytes::from("[0]".repeat(1000))).boxed_unsync())
                .unwrap();
        }
        let release = Arc::clone(&self.release);
        let events = futures::stream::unfold(0, move |n| {
            let release = Arc::clone(&release);
            async move {
                match n {
                    0 => Some((Ok(Frame::data(Bytes::from_static(b"data: one\n\n"))), 1)),
                    1 => {
                        release.notified().await;
                        Some((Ok(Frame::data(Bytes::from_static(b"data: two\n\n"))), 2))
                    }
                    _ => None,
                }
            }
        });
        http::Response::builder()
            .header(header::CONTENT_TYPE, "text/event-stream")
            .body(StreamBody::new(events).boxed_unsync())
            .unwrap()
    }
}

/// A request of `kind` on the route under `prefix` (`""`, `"limited"` or
/// `"staff"`), with the API key `key` if there is one.
fn request(
    kind: Kind,
    gw: SocketAddr,
    prefix: &str,
    key: Option<&str>,
) -> http::Request<Full<Bytes>> {
    let base = if prefix.is_empty() {
        format!("http://{gw}")
    } else {
        format!("http://{gw}/{prefix}")
    };
    let builder = http::Request::builder().header(header::ORIGIN, ORIGIN);
    let mut builder = match kind {
        Kind::WebSocket => builder
            .uri(format!("{base}/ws"))
            .header(header::CONNECTION, "Upgrade")
            .header(header::UPGRADE, "websocket")
            .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
            .header("sec-websocket-version", "13"),
        Kind::Sse => builder
            .uri(format!("{base}/events"))
            .header(header::ACCEPT, "text/event-stream"),
        Kind::Grpc => {
            let service = if prefix.is_empty() { "pkg" } else { prefix };
            builder
                .method(Method::POST)
                .uri(format!("http://{gw}/{service}.Echo/Chat"))
                .header(header::CONTENT_TYPE, "application/grpc")
        }
    };
    if let Some(key) = key {
        builder = builder.header("x-api-key", key);
    }
    let body = if kind == Kind::Grpc {
        grpc_frame(b"one")
    } else {
        Bytes::new()
    };
    builder.body(Full::new(body)).unwrap()
}

/// A gRPC message frame: uncompressed flag, big-endian length, payload.
fn grpc_frame(payload: &[u8]) -> Bytes {
    let mut frame = vec![0u8];
    frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    frame.extend_from_slice(payload);
    Bytes::from(frame)
}

/// Send `req` (over HTTP/2 for gRPC, else HTTP/1.1); return the response head.
async fn head(kind: Kind, req: http::Request<Full<Bytes>>) -> (StatusCode, HeaderMap) {
    let client = hyper_util::client::legacy::Client::builder(TokioExecutor::new())
        .http2_only(kind == Kind::Grpc)
        .build_http();
    let resp = tokio::time::timeout(Duration::from_secs(5), client.request(req))
        .await
        .expect("a response head within 5s")
        .expect("request");
    (resp.status(), resp.headers().clone())
}

async fn start() -> (Upstream, Gateway) {
    let (upstream, addr) = Upstream::spawn().await;
    (upstream, Gateway::start(addr, "", CONFIG).await)
}

/// The status of an accepted request.
fn accepted(kind: Kind) -> StatusCode {
    match kind {
        Kind::WebSocket => StatusCode::SWITCHING_PROTOCOLS,
        Kind::Sse | Kind::Grpc => StatusCode::OK,
    }
}

/// Without a token, or with a wrong one, the caller gets 401 and the upstream
/// is never contacted. The refusal carries CORS headers so a browser can read
/// it, as on any other route.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_missing_or_wrong_token_is_refused_before_the_upstream() {
    let (upstream, gw) = start().await;
    let mut let_through = Vec::new();
    for kind in ALL {
        for key in [None, Some("wrong-key")] {
            let (status, headers) = head(kind, request(kind, gw.addr, "", key)).await;
            let allow_origin = headers.get(header::ACCESS_CONTROL_ALLOW_ORIGIN);
            if status != StatusCode::UNAUTHORIZED || allow_origin.is_none_or(|v| v != ORIGIN) {
                let_through.push((kind, key, status, allow_origin.cloned()));
            }
        }
    }
    assert!(let_through.is_empty(), "not refused: {let_through:#?}");
    assert_eq!(
        upstream.hits(),
        0,
        "no refused request reaches the upstream"
    );
    gw.stop().await;
}

/// A valid token without the role the route requires is refused with 403.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_caller_without_the_required_role_is_refused() {
    let (upstream, gw) = start().await;
    let mut statuses = Vec::new();
    for kind in ALL {
        let (status, _) = head(kind, request(kind, gw.addr, "staff", Some(KEY))).await;
        statuses.push((kind, status));
    }
    assert_eq!(statuses, ALL.map(|kind| (kind, StatusCode::FORBIDDEN)));
    assert_eq!(upstream.hits(), 0);
    gw.stop().await;
}

/// Without `global_enforce`, a route that requires a role still refuses a
/// caller with no token.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_required_role_needs_a_token_without_global_enforce() {
    let (upstream, addr) = Upstream::spawn().await;
    let config = CONFIG.replace("global_enforce: true", "global_enforce: false");
    let gw = Gateway::start(addr, "", &config).await;
    let mut statuses = Vec::new();
    for kind in ALL {
        let (status, _) = head(kind, request(kind, gw.addr, "staff", None)).await;
        statuses.push((kind, status));
    }
    assert_eq!(statuses, ALL.map(|kind| (kind, StatusCode::UNAUTHORIZED)));
    assert_eq!(upstream.hits(), 0);
    gw.stop().await;
}

/// A route's rate limit counts streamed requests.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_route_rate_limit_applies() {
    let (upstream, gw) = start().await;
    let mut statuses = Vec::new();
    for kind in ALL {
        let send = || head(kind, request(kind, gw.addr, "limited", Some(KEY)));
        statuses.push((kind, send().await.0, send().await.0));
    }
    assert_eq!(
        statuses,
        ALL.map(|kind| (kind, accepted(kind), StatusCode::TOO_MANY_REQUESTS))
    );
    assert_eq!(upstream.hits(), ALL.len());
    gw.stop().await;
}

/// Authentication skips `OPTIONS` so CORS preflights work. An upgrade header
/// on one (or on any method but GET, which is all a handshake can use) must
/// not turn it into a WebSocket to the upstream.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_get_can_open_a_websocket() {
    let (_upstream, gw) = start().await;
    for method in [Method::OPTIONS, Method::POST] {
        let mut req = request(Kind::WebSocket, gw.addr, "", None);
        *req.method_mut() = method.clone();
        let (status, _) = head(Kind::WebSocket, req).await;
        assert_ne!(status, StatusCode::SWITCHING_PROTOCOLS, "{method}");
    }
    gw.stop().await;
}

/// Asking for an event stream does not exempt a response that is not one from
/// the middleware that works on bodies.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_accept_header_does_not_change_how_json_is_handled() {
    let (_upstream, gw) = start().await;
    for accept in ["application/json", "text/event-stream"] {
        let req = http::Request::get(format!("http://{}/json", gw.addr))
            .header(header::ACCEPT, accept)
            .header(header::ACCEPT_ENCODING, "gzip")
            .header("x-api-key", KEY)
            .body(Full::new(Bytes::new()))
            .unwrap();
        let (status, headers) = head(Kind::Sse, req).await;
        assert_eq!(status, StatusCode::OK, "{accept}");
        assert_eq!(
            headers
                .get(header::CONTENT_ENCODING)
                .and_then(|v| v.to_str().ok()),
            Some("gzip"),
            "{accept}"
        );
    }
    gw.stop().await;
}

/// An authenticated WebSocket carries messages both ways.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_authenticated_websocket_works() {
    let (_upstream, gw) = start().await;
    let mut req = format!("ws://{}/ws", gw.addr)
        .into_client_request()
        .unwrap();
    req.headers_mut().insert("x-api-key", KEY.parse().unwrap());
    let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    for text in ["one", "two"] {
        ws.send(Message::Text(text.into())).await.unwrap();
        let echo = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match ws.next().await.unwrap().unwrap() {
                    Message::Text(text) => return text,
                    _ => continue,
                }
            }
        })
        .await
        .expect("an echo within 5s");
        assert_eq!(echo, text);
    }
    ws.close(None).await.unwrap();
    gw.stop().await;
}

/// An authenticated SSE stream arrives event by event, unmodified, even when
/// compression is on (the default) and the client accepts it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_authenticated_sse_stream_arrives_event_by_event() {
    let (upstream, gw) = start().await;
    let mut req = request(Kind::Sse, gw.addr, "", Some(KEY));
    req.headers_mut()
        .insert(header::ACCEPT_ENCODING, "gzip, br".parse().unwrap());
    let resp = tokio::time::timeout(
        Duration::from_secs(5),
        support::client::<Full<Bytes>>().request(req),
    )
    .await
    .expect("the head arrives while the stream is open")
    .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()[header::CONTENT_TYPE],
        "text/event-stream",
        "{:?}",
        resp.headers()
    );
    assert!(!resp.headers().contains_key(header::CONTENT_LENGTH));
    assert!(!resp.headers().contains_key(header::CONTENT_ENCODING));
    assert_eq!(resp.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], ORIGIN);

    let mut body = resp.into_body();
    assert_eq!(next_data(&mut body).await, "data: one\n\n");
    // The upstream sends the second event only once the first has arrived.
    upstream.release.notify_one();
    assert_eq!(next_data(&mut body).await, "data: two\n\n");
    gw.stop().await;
}

/// An authenticated bidirectional RPC flows message by message, also on a
/// rate limited route, and ends with the upstream's trailers.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_authenticated_grpc_stream_flows_both_ways() {
    let (_upstream, gw) = start().await;
    for prefix in ["", "limited"] {
        let (tx, rx) = mpsc::channel::<Bytes>(4);
        let frames = futures::stream::unfold(rx, |mut rx| async move {
            rx.recv()
                .await
                .map(|data| (Ok::<_, Infallible>(Frame::data(data)), rx))
        });
        let req = request(Kind::Grpc, gw.addr, prefix, Some(KEY))
            .map(|_| StreamBody::new(Box::pin(frames)));
        let client = hyper_util::client::legacy::Client::builder(TokioExecutor::new())
            .http2_only(true)
            .build_http();
        tx.send(grpc_frame(b"one")).await.unwrap();
        let resp = tokio::time::timeout(Duration::from_secs(5), client.request(req))
            .await
            .expect("the head arrives while the request stream is open")
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let mut body = resp.into_body();
        assert_eq!(next_data(&mut body).await, grpc_frame(b"one"));
        tx.send(grpc_frame(b"two")).await.unwrap();
        assert_eq!(next_data(&mut body).await, grpc_frame(b"two"));
        drop(tx);
        let trailers = body.collect().await.unwrap().trailers().cloned();
        assert_eq!(trailers.expect("trailers")["grpc-status"], "0");
    }
    gw.stop().await;
}

/// The next data frame of a response body, within 5 seconds.
async fn next_data(body: &mut Incoming) -> Bytes {
    loop {
        let frame = tokio::time::timeout(Duration::from_secs(5), body.frame())
            .await
            .expect("a frame within 5s (is the body being buffered?)")
            .expect("the stream is still open")
            .expect("no stream error");
        if let Ok(data) = frame.into_data() {
            if !data.is_empty() {
                return data;
            }
        }
    }
}
