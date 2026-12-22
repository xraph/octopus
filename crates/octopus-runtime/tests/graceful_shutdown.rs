//! Shutting down waits for the requests that are still running, and for
//! nothing else: up to `shutdown_timeout`, and not at all when there are none.

mod support;

use bytes::Bytes;
use http::{header, Request, Response};
use http_body_util::combinators::UnsyncBoxBody;
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::body::{Frame, Incoming};
use hyper_util::rt::{TokioExecutor, TokioIo};
use octopus_runtime::ServerBuilder;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::time::{Duration, Instant};
use support::{client, free_port, wait_for, Gateway};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

/// Longer than any test here takes, so a gateway that waits it out fails.
const TIMEOUT: &str = "20s";
/// What a gateway with nothing to wait for may take.
const PROMPT: Duration = Duration::from_secs(3);
/// Long enough to notice a gateway that does not wait.
const A_WHILE: Duration = Duration::from_millis(500);

const ROUTES: &str = "  - {path: /json, methods: [GET], upstream: up}
  - {path: /slow, methods: [GET], upstream: up}
  - {path: /download, methods: [GET], upstream: up}
  - {path: /events, methods: [GET], upstream: up}
  - {path: /big, methods: [GET], upstream: up}
  - {path: /ws, methods: [GET], upstream: up}";

/// Size of the `/big` response, more than the sockets between hold.
const BIG: usize = 32 * 1024 * 1024;

/// An upstream whose `/slow` answers, and whose `/download` and `/events`
/// end, when the returned token is cancelled. It accepts WebSockets on `/ws`.
async fn spawn_upstream() -> (CancellationToken, SocketAddr) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let release = CancellationToken::new();
    let state = release.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let state = state.clone();
            tokio::spawn(async move {
                let service = hyper::service::service_fn(move |req| {
                    let state = state.clone();
                    async move { Ok::<_, Infallible>(serve(state, req).await) }
                });
                let _ = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new())
                    .serve_connection_with_upgrades(TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    (release, addr)
}

async fn serve(
    release: CancellationToken,
    mut req: Request<Incoming>,
) -> Response<UnsyncBoxBody<Bytes, Infallible>> {
    let content_type = match req.uri().path() {
        "/ws" => {
            let resp = octopus_protocols::build_upgrade_response(&req).unwrap();
            let on_upgrade = hyper::upgrade::on(&mut req);
            tokio::spawn(async move {
                let mut io = TokioIo::new(on_upgrade.await.unwrap());
                let _ = tokio::io::copy(&mut io, &mut tokio::io::sink()).await;
            });
            return resp.map(BodyExt::boxed_unsync);
        }
        "/download" => "application/octet-stream",
        "/events" => "text/event-stream",
        path => {
            if path == "/slow" {
                release.cancelled().await;
            }
            let body = if path == "/big" {
                Bytes::from(vec![b'x'; BIG])
            } else {
                Bytes::from_static(b"{}")
            };
            return Response::new(Full::new(body).boxed_unsync());
        }
    };
    let frames = futures::stream::unfold(0, move |n| {
        let release = release.clone();
        async move {
            match n {
                0 => Some((Ok(Frame::data(Bytes::from_static(b"first"))), 1)),
                1 => {
                    release.cancelled().await;
                    Some((Ok(Frame::data(Bytes::from_static(b" last"))), 2))
                }
                _ => None,
            }
        }
    });
    Response::builder()
        .header(header::CONTENT_TYPE, content_type)
        .body(StreamBody::new(frames).boxed_unsync())
        .unwrap()
}

fn get(gw: &Gateway, path: &str) -> Request<Full<Bytes>> {
    let mut req = Request::get(format!("http://{}{path}", gw.addr));
    if path == "/events" {
        req = req.header(header::ACCEPT, "text/event-stream");
    }
    req.body(Full::default()).unwrap()
}

/// Requests that are done do not hold up the shutdown, nor do the idle
/// connections their clients keep open.
#[tokio::test]
async fn an_idle_gateway_stops_promptly() {
    let (_release, upstream) = spawn_upstream().await;
    let gw = Gateway::start_draining(upstream, TIMEOUT, "", ROUTES).await;
    // Both keep their connection, and the last has sent nothing on it.
    let http1 = client::<Full<Bytes>>();
    let http2 = hyper_util::client::legacy::Client::builder(TokioExecutor::new())
        .http2_only(true)
        .build_http::<Full<Bytes>>();
    let _silent = TcpStream::connect(gw.addr).await.unwrap();
    for _ in 0..3 {
        for client in [&http1, &http2] {
            let resp = client.request(get(&gw, "/json")).await.unwrap();
            assert_eq!(resp.status(), 200);
            resp.into_body().collect().await.unwrap();
        }
    }
    gw.begin_shutdown();
    gw.stopped(PROMPT).await;
}

/// A request the upstream has not answered yet is waited for and answered, and
/// the gateway stops right after.
#[tokio::test]
async fn a_slow_request_is_answered_before_the_gateway_stops() {
    let (release, upstream) = spawn_upstream().await;
    let gw = Gateway::start_draining(upstream, TIMEOUT, "", ROUTES).await;
    let request = tokio::spawn(client().request(get(&gw, "/slow")));
    tokio::time::sleep(A_WHILE).await;
    gw.begin_shutdown();
    tokio::time::sleep(A_WHILE).await;
    assert!(!gw.is_stopped(), "stopped with a request running");
    release.cancel();
    let resp = request.await.unwrap().unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.into_body().collect().await.unwrap().to_bytes(), "{}");
    gw.stopped(PROMPT).await;
}

/// So is a response whose body is still being sent, event streams included.
#[tokio::test]
async fn an_open_response_body_is_waited_for() {
    for path in ["/download", "/events"] {
        let (release, upstream) = spawn_upstream().await;
        let gw = Gateway::start_draining(upstream, TIMEOUT, "", ROUTES).await;
        let resp = client().request(get(&gw, path)).await.unwrap();
        gw.begin_shutdown();
        tokio::time::sleep(A_WHILE).await;
        assert!(!gw.is_stopped(), "stopped with {path} open");
        release.cancel();
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(body, "first last", "{path}");
        gw.stopped(PROMPT).await;
    }
}

/// A WebSocket is waited for until it closes.
#[tokio::test]
async fn an_open_websocket_is_waited_for() {
    let (_release, upstream) = spawn_upstream().await;
    let gw = Gateway::start_draining(upstream, TIMEOUT, "", ROUTES).await;
    let (socket, _) = tokio_tungstenite::connect_async(format!("ws://{}/ws", gw.addr))
        .await
        .unwrap();
    gw.begin_shutdown();
    tokio::time::sleep(A_WHILE).await;
    assert!(!gw.is_stopped(), "stopped with a WebSocket open");
    drop(socket);
    gw.stopped(PROMPT).await;
}

/// A stream that never ends holds the gateway for `shutdown_timeout`, no
/// longer.
#[tokio::test]
async fn an_endless_stream_is_cut_off_at_the_timeout() {
    let (_release, upstream) = spawn_upstream().await;
    let gw = Gateway::start_draining(upstream, "1s", "", ROUTES).await;
    let _resp = client().request(get(&gw, "/events")).await.unwrap();
    let start = Instant::now();
    gw.begin_shutdown();
    gw.stopped(PROMPT).await;
    assert!(start.elapsed() >= Duration::from_secs(1));
}

/// A response the gateway has finished with but not yet written out reaches a
/// slow client before `run` returns, since the process exits then.
#[tokio::test]
async fn a_response_is_written_out_before_the_gateway_stops() {
    let (_release, upstream) = spawn_upstream().await;
    let addr = free_port();
    let yaml = format!(
        r#"
gateway:
  listen: "{addr}"
  shutdown_timeout: {TIMEOUT}
  pre_stop_delay: 0s
  stream_response_bodies: false
upstreams:
  - name: up
    instances:
      - {{id: u1, host: "{}", port: {}}}
routes:
{ROUTES}
"#,
        upstream.ip(),
        upstream.port()
    );
    let (started, shutdown) = tokio::sync::oneshot::channel();
    // A runtime of its own, dropped with its connections when `run` returns.
    let process = std::thread::spawn(move || {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let cfg = octopus_config::load_str(&yaml, octopus_config::ConfigFormat::Yaml).unwrap();
            let server = ServerBuilder::new()
                .config(cfg)
                .enable_farp(false)
                .enable_plugins(false)
                .build()
                .await
                .unwrap();
            started.send(server.shutdown_signal()).ok().unwrap();
            server.run().await.unwrap();
        });
        runtime.shutdown_background();
    });
    let shutdown = shutdown.await.unwrap();
    wait_for(addr).await;

    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream
        .write_all(b"GET /big HTTP/1.1\r\nHost: gateway.test\r\n\r\n")
        .await
        .unwrap();
    let mut received = vec![0; 1024];
    stream.read_exact(&mut received).await.unwrap();
    shutdown.trigger();
    tokio::time::sleep(A_WHILE).await;
    // Reads to the end: the gateway closes the connection after the response.
    tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut received))
        .await
        .expect("the connection closes")
        .unwrap();
    let head = received.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
    assert_eq!(received.len() - head, BIG);
    tokio::task::spawn_blocking(move || process.join().unwrap())
        .await
        .unwrap();
}
