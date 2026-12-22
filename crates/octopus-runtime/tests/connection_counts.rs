//! The gateway counts a request on the upstream instance that serves it from
//! the moment the instance is picked until the response body ends or is
//! dropped, and an SSE stream on itself for as long as the stream is open.
//!
//! Each test serves a real `RequestHandler` over TCP, so a client that
//! goes away is noticed the way it is in production, and reads the counts from
//! the handler and the router.

use bytes::Bytes;
use http::{header, Request, Response, StatusCode};
use http_body_util::combinators::UnsyncBoxBody;
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::body::{Frame, Incoming};
use hyper_util::client::legacy::Client;
use hyper_util::rt::{TokioExecutor, TokioIo};
use octopus_core::middleware::{Body as ChainBody, Middleware, Next};
use octopus_core::types::LoadBalanceStrategy;
use octopus_core::{Result, UpstreamCluster, UpstreamInstance};
use octopus_proxy::{HttpClient, HttpProxy, ProxyConfig};
use octopus_router::{RouteBuilder, Router};
use octopus_runtime::RequestHandler;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

const TEST_CERT: &str = "-----BEGIN CERTIFICATE-----
MIIBqTCCAVCgAwIBAgIUdXZJNtio8+gPkOsw2TsTczF8LiAwCgYIKoZIzj0EAwIw
GDEWMBQGA1UEAwwNb2N0b3B1cy5sb2NhbDAeFw0yNjA1MzAxOTAxMDBaFw0zNjA1
MjcxOTAxMDBaMBgxFjAUBgNVBAMMDW9jdG9wdXMubG9jYWwwWTATBgcqhkjOPQIB
BggqhkjOPQMBBwNCAARg9r23sThOLJ0CVVqTeLLbkQSbl/fAMZJwLhzCrGHJXk0e
xP7K73agVp3RiDz7w/rmMBCmhSCppD+vpl7vMnZ9o3gwdjAdBgNVHQ4EFgQU4Lgf
Lbz635DVurCsZ3dWSqQ2eJAwHwYDVR0jBBgwFoAU4LgfLbz635DVurCsZ3dWSqQ2
eJAwDwYDVR0TAQH/BAUwAwEB/zAjBgNVHREEHDAagg1vY3RvcHVzLmxvY2Fsggls
b2NhbGhvc3QwCgYIKoZIzj0EAwIDRwAwRAIgZo1rDiv07r7Sc8bMkOb/WVCmL6m8
AbWTroKXTQjea7oCIFC3gsegwlyDazwLWcXPoq/9orb8RokhQlRjTtmCzW6P
-----END CERTIFICATE-----
";

const TEST_KEY: &str = "-----BEGIN PRIVATE KEY-----
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgdWBkKWLdsDaJ1ERt
VsIFX7+uAgAU2d0mbk+Hls1GCeKhRANCAARg9r23sThOLJ0CVVqTeLLbkQSbl/fA
MZJwLhzCrGHJXk0exP7K73agVp3RiDz7w/rmMBCmhSCppD+vpl7vMnZ9
-----END PRIVATE KEY-----
";

/// The upstream. By path:
/// - `/json` answers at once, `/unavailable` with a `503`
/// - `/slow` answers once the test releases it
/// - `/download` and a gRPC `/pkg.Echo/Chat` send one frame, then stay open and
///   silent until the test releases them; anything else does so as SSE
/// - a WebSocket upgrade is accepted and stays open until the client closes it
#[derive(Clone, Default)]
struct Upstream {
    hits: Arc<AtomicUsize>,
    /// Streams the gateway has not finished with.
    open: Arc<AtomicUsize>,
    release: CancellationToken,
}

/// Lowers `open` when the upstream's response body is dropped.
struct Open(Arc<AtomicUsize>);

impl Drop for Open {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Upstream {
    async fn spawn(tls: bool) -> (Self, SocketAddr) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let up = Self::default();
        let state = up.clone();
        let acceptor = tls.then(|| {
            let config = octopus_tls::build_server_config_from_pem(
                TEST_CERT.as_bytes(),
                TEST_KEY.as_bytes(),
            )
            .unwrap();
            octopus_tls::TlsAcceptor::from_server_config(Arc::new(config))
        });
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let state = state.clone();
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    match acceptor {
                        Some(acceptor) => {
                            if let Ok(stream) = acceptor.accept(stream).await {
                                state.connection(stream).await;
                            }
                        }
                        None => state.connection(stream).await,
                    }
                });
            }
        });
        (up, addr)
    }

    async fn connection<IO>(self, io: IO)
    where
        IO: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        let service = hyper::service::service_fn(move |req| {
            let state = self.clone();
            async move { Ok::<_, Infallible>(state.serve(req).await) }
        });
        let _ = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new())
            .serve_connection_with_upgrades(TokioIo::new(io), service)
            .await;
    }

    async fn serve(
        &self,
        mut req: Request<Incoming>,
    ) -> Response<UnsyncBoxBody<Bytes, Infallible>> {
        self.hits.fetch_add(1, Ordering::SeqCst);
        if octopus_protocols::is_websocket_upgrade(&req) {
            let resp = octopus_protocols::build_upgrade_response(&req).unwrap();
            let on_upgrade = hyper::upgrade::on(&mut req);
            tokio::spawn(async move {
                let mut io = TokioIo::new(on_upgrade.await.unwrap());
                let _ = tokio::io::copy(&mut io, &mut tokio::io::sink()).await;
            });
            return resp.map(BodyExt::boxed_unsync);
        }
        let content_type = match req.uri().path() {
            path @ ("/json" | "/slow" | "/unavailable") => {
                if path == "/slow" {
                    self.release.cancelled().await;
                }
                return Response::builder()
                    .status(if path == "/unavailable" { 503 } else { 200 })
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Full::new(Bytes::from_static(b"{}")).boxed_unsync())
                    .unwrap();
            }
            "/download" => "application/octet-stream",
            "/pkg.Echo/Chat" => "application/grpc",
            _ => "text/event-stream",
        };
        self.open.fetch_add(1, Ordering::SeqCst);
        let open = Open(Arc::clone(&self.open));
        let release = self.release.clone();
        let events = futures::stream::unfold((true, open), move |(first, open)| {
            let release = release.clone();
            async move {
                if first {
                    let event = Bytes::from_static(b"data: one\n\n");
                    return Some((Ok(Frame::data(event)), (false, open)));
                }
                release.cancelled().await;
                None
            }
        });
        let host = req.headers().get(header::HOST).cloned();
        let mut resp = Response::builder()
            .header(header::CONTENT_TYPE, content_type)
            .header("x-seen-uri", req.uri().to_string())
            .body(StreamBody::new(events).boxed_unsync())
            .unwrap();
        if let Some(host) = host {
            resp.headers_mut().insert("x-seen-host", host);
        }
        resp
    }
}

/// What a test middleware does with the response.
#[derive(Clone, Copy, Debug)]
enum Chain {
    /// Pass it on.
    Pass,
    /// Drop it and answer with its own.
    Replace,
    /// Fail after the upstream has answered.
    Fail,
    /// Drop it, call the upstream again and pass that response on.
    Retry,
}

#[async_trait::async_trait]
impl Middleware for Chain {
    async fn call(&self, req: Request<ChainBody>, next: Next) -> Result<Response<ChainBody>> {
        let again = Request::builder()
            .method(req.method())
            .uri(req.uri())
            .header(header::ACCEPT, "text/event-stream")
            .header(header::HOST, "gateway.test")
            .body(ChainBody::default())
            .unwrap();
        let response = next.clone().run(req).await?;
        match self {
            Self::Pass => Ok(response),
            Self::Replace => Ok(Response::new(ChainBody::from("replaced"))),
            Self::Fail => Err(octopus_core::Error::Internal("refused".to_string())),
            Self::Retry => next.run(again).await,
        }
    }

    fn needs_response_body(
        &self,
        _req: &http::request::Parts,
        _resp: &http::response::Parts,
    ) -> bool {
        false
    }
}

/// Every path that streams its response, with the kind of request it takes.
const STREAMS: [&str; 3] = ["/events", "/download", "/pkg.Echo/Chat"];

/// A gateway in front of `instances`, balanced by `least_connections`.
struct Gateway {
    addr: SocketAddr,
    handler: RequestHandler,
    router: Arc<Router>,
    /// The total the admin API reports.
    requests: Arc<AtomicUsize>,
}

impl Gateway {
    async fn start(instances: Vec<UpstreamInstance>, chain: Option<Chain>) -> Self {
        Self::start_with(instances, chain, |_| {}).await
    }

    async fn start_with(
        instances: Vec<UpstreamInstance>,
        chain: Option<Chain>,
        configure: impl FnOnce(&mut RequestHandler),
    ) -> Self {
        let router = Arc::new(Router::new());
        let mut cluster = UpstreamCluster::new("up");
        cluster.strategy = LoadBalanceStrategy::LeastConnections;
        for instance in instances {
            cluster.add_instance(instance);
        }
        router.register_upstream(cluster);
        for path in [
            "/events",
            "/json",
            "/unavailable",
            "/slow",
            "/download",
            "/ws",
        ] {
            router
                .add_route(
                    RouteBuilder::new()
                        .method(http::Method::GET)
                        .path(path)
                        .upstream_name("up")
                        .build()
                        .unwrap(),
                )
                .unwrap();
        }
        router
            .add_route(
                RouteBuilder::new()
                    .method(http::Method::POST)
                    .path("/pkg.Echo/Chat")
                    .upstream_name("up")
                    .build()
                    .unwrap(),
            )
            .unwrap();
        let client = HttpClient::with_timeout(Duration::from_secs(5));
        let chain: Vec<Arc<dyn Middleware>> = chain
            .into_iter()
            .map(|c| Arc::new(c) as Arc<dyn Middleware>)
            .collect();
        let requests: Arc<AtomicUsize> = Arc::default();
        let mut handler = RequestHandler::with_features(
            Arc::clone(&router),
            Arc::new(HttpProxy::new(client, ProxyConfig::default())),
            Arc::clone(&requests),
            chain.into(),
            None,
            Arc::new([]),
        );
        configure(&mut handler);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let serving = handler.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let handler = serving.clone();
                tokio::spawn(async move {
                    let service = hyper::service::service_fn(move |req: Request<Incoming>| {
                        let handler = handler.clone();
                        async move { handler.handle(req).await }
                    });
                    let _ = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new())
                        .serve_connection_with_upgrades(TokioIo::new(stream), service)
                        .await;
                });
            }
        });
        Self {
            addr,
            handler,
            router,
            requests,
        }
    }

    /// The gateway's SSE count, and each instance's connection count as the
    /// load balancer and the admin API see it.
    fn counts(&self) -> (usize, Vec<u32>) {
        let cluster = self.router.get_upstream("up").unwrap();
        (
            self.handler.active_sse_connections(),
            cluster
                .instances
                .iter()
                .map(UpstreamInstance::active_connections)
                .collect(),
        )
    }

    /// Each instance's connection count.
    fn instances(&self) -> Vec<u32> {
        self.counts().1
    }

    /// The request `path` takes: a gRPC call, or a `GET` that accepts SSE
    /// except where the test is about ordinary requests.
    fn get(&self, path: &str) -> Request<Full<Bytes>> {
        let uri = format!("http://{}{path}", self.addr);
        match path {
            "/pkg.Echo/Chat" => Request::post(uri)
                .header(header::CONTENT_TYPE, "application/grpc")
                .body(Full::new(Bytes::from_static(b"\0\0\0\0\0")))
                .unwrap(),
            "/download" | "/slow" | "/unavailable" => {
                Request::get(uri).body(Full::default()).unwrap()
            }
            _ => Request::get(uri)
                .header(header::ACCEPT, "text/event-stream")
                .body(Full::default())
                .unwrap(),
        }
    }

    /// Send the request `path` takes; return the response head.
    async fn send(&self, path: &str, http2: bool) -> Response<Incoming> {
        let client = Client::builder(TokioExecutor::new())
            .http2_only(http2)
            .build_http();
        within(client.request(self.get(path))).await.unwrap()
    }

    /// Open an SSE stream and read its first event.
    async fn open(&self, http2: bool) -> Response<Incoming> {
        self.open_path("/events", http2).await
    }

    /// Open a stream and read its first frame.
    async fn open_path(&self, path: &str, http2: bool) -> Response<Incoming> {
        let mut resp = self.send(path, http2).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let frame = within(resp.body_mut().frame()).await.unwrap().unwrap();
        assert_eq!(frame.into_data().unwrap(), "data: one\n\n");
        resp
    }
}

fn plain(id: &str, addr: SocketAddr) -> UpstreamInstance {
    UpstreamInstance::new(id, addr.ip().to_string(), addr.port())
}

async fn within<F: std::future::Future>(fut: F) -> F::Output {
    tokio::time::timeout(Duration::from_secs(5), fut)
        .await
        .expect("finished within 5s")
}

/// Wait for `get` to return `want`; fail with what it returned instead.
async fn eventually<T: PartialEq + std::fmt::Debug>(what: &str, want: T, get: impl Fn() -> T) {
    for _ in 0..150 {
        if get() == want {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(get(), want, "{what}");
}

/// Both counts are up while a stream is open and back at zero once the
/// upstream ends it, with and without a middleware chain.
#[tokio::test]
async fn counts_return_to_zero_when_the_stream_ends() {
    for chain in [None, Some(Chain::Pass)] {
        let (upstream, addr) = Upstream::spawn(false).await;
        let gw = Gateway::start(vec![plain("u1", addr)], chain).await;
        let first = gw.open(false).await;
        let second = gw.open(true).await;
        assert_eq!(gw.counts(), (2, vec![2]), "two open streams, {chain:?}");
        upstream.release.cancel();
        for resp in [first, second] {
            within(resp.into_body().collect()).await.unwrap();
        }
        eventually(&format!("after the end, {chain:?}"), (0, vec![0]), || {
            gw.counts()
        })
        .await;
    }
}

/// A client that goes away while the stream is silent releases both counts,
/// and the upstream's stream is closed.
#[tokio::test]
async fn counts_return_to_zero_when_the_client_disconnects() {
    for chain in [None, Some(Chain::Pass)] {
        for http2 in [false, true] {
            let case = format!("{chain:?}, http2: {http2}");
            let (upstream, addr) = Upstream::spawn(false).await;
            let gw = Gateway::start(vec![plain("u1", addr)], chain).await;
            let resp = gw.open(http2).await;
            assert_eq!(gw.counts(), (1, vec![1]), "open, {case}");
            drop(resp);
            eventually(&format!("disconnected, {case}"), (0, vec![0]), || {
                gw.counts()
            })
            .await;
            eventually(&format!("upstream closed, {case}"), 0, || {
                upstream.open.load(Ordering::SeqCst)
            })
            .await;
        }
    }
}

/// A stream whose response never reaches the client, because a middleware
/// answered with its own or failed, is not counted.
#[tokio::test]
async fn counts_return_to_zero_when_a_middleware_drops_the_response() {
    for chain in [Chain::Replace, Chain::Fail] {
        let (upstream, addr) = Upstream::spawn(false).await;
        let gw = Gateway::start(vec![plain("u1", addr)], Some(chain)).await;
        let result = gw.handler.handle(gw.get("/events")).await;
        assert_eq!(upstream.hits.load(Ordering::SeqCst), 1, "{chain:?}");
        assert_eq!(gw.counts(), (0, vec![0]), "{chain:?}");
        eventually("upstream closed", 0, || {
            upstream.open.load(Ordering::SeqCst)
        })
        .await;
        drop(result);
    }
}

/// A middleware that sends the request twice leaves one stream open.
#[tokio::test]
async fn a_retried_stream_is_counted_once() {
    let (upstream, addr) = Upstream::spawn(false).await;
    let gw = Gateway::start(vec![plain("u1", addr)], Some(Chain::Retry)).await;
    let resp = gw.open(false).await;
    assert_eq!(upstream.hits.load(Ordering::SeqCst), 2);
    assert_eq!(gw.counts(), (1, vec![1]));
    drop(resp);
    eventually("disconnected", (0, vec![0]), || gw.counts()).await;
}

/// The upstream gets the path and query the client sent, less a stripped
/// prefix, also when that leaves no path.
#[tokio::test]
async fn the_upstream_gets_the_path_and_query() {
    let (_upstream, addr) = Upstream::spawn(false).await;
    let gw = Gateway::start(vec![plain("u1", addr)], None).await;
    gw.router
        .add_route(
            RouteBuilder::new()
                .method(http::Method::GET)
                .path("/strip")
                .upstream_name("up")
                .strip_prefix("/strip")
                .build()
                .unwrap(),
        )
        .unwrap();
    for (sent, seen) in [
        ("/events?a=1&b=%20", "/events?a=1&b=%20"),
        ("/strip", "/"),
        ("/strip?a=1", "/?a=1"),
    ] {
        let resp = gw.handler.handle(gw.get(sent)).await.unwrap();
        assert_eq!(resp.headers()["x-seen-uri"], seen, "{sent}");
    }
}

/// `Accept: text/event-stream` on an ordinary response, and an upstream that
/// cannot be reached, leave nothing behind.
#[tokio::test]
async fn other_outcomes_leave_no_count() {
    let (_upstream, addr) = Upstream::spawn(false).await;
    let gw = Gateway::start(vec![plain("u1", addr)], None).await;
    let resp = gw.handler.handle(gw.get("/json")).await.unwrap();
    assert_eq!(resp.into_body().collect().await.unwrap().to_bytes(), "{}");
    assert_eq!(gw.counts(), (0, vec![0]), "json");

    let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = closed.local_addr().unwrap();
    drop(closed);
    let gw = Gateway::start(vec![plain("u1", addr)], None).await;
    assert!(gw.handler.handle(gw.get("/events")).await.is_err());
    assert_eq!(gw.counts(), (0, vec![0]), "unreachable");
}

/// A finished stream leaves no task running in the gateway.
#[tokio::test]
async fn a_finished_stream_leaves_no_task() {
    let (_upstream, addr) = Upstream::spawn(false).await;
    let gw = Gateway::start(vec![plain("u1", addr)], None).await;
    let tasks = || {
        tokio::runtime::Handle::current()
            .metrics()
            .num_alive_tasks()
    };
    let before = tasks();
    for _ in 0..20 {
        let resp = gw.handler.handle(gw.get("/events")).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }
    eventually("tasks", before, tasks).await;
}

/// Open streams steer `least_connections`: the next one goes to the instance
/// with fewer, and an instance whose stream has ended is used again.
#[tokio::test]
async fn least_connections_sees_open_streams() {
    let (a, a_addr) = Upstream::spawn(false).await;
    let (b, b_addr) = Upstream::spawn(false).await;
    let gw = Gateway::start(vec![plain("a", a_addr), plain("b", b_addr)], None).await;
    let first = gw.open(false).await;
    let _second = gw.open(false).await;
    let hits = || (a.hits.load(Ordering::SeqCst), b.hits.load(Ordering::SeqCst));
    assert_eq!(hits(), (1, 1), "one stream each");
    drop(first);
    eventually("the first ended", (1, vec![0, 1]), || gw.counts()).await;
    let _third = gw.open(false).await;
    assert_eq!(hits(), (2, 1), "the idle instance is used again");
}

/// An `https` upstream streams too. It is sent its own address as `Host`, as
/// on any other proxied request.
#[tokio::test]
async fn an_https_upstream_streams() {
    let (_upstream, addr) = Upstream::spawn(true).await;
    let mut instance = plain("u1", addr);
    instance.set_tls(true, Some("localhost".to_string()), false);
    let gw = Gateway::start(vec![instance], None).await;
    let resp = gw.open(false).await;
    assert_eq!(resp.headers()["x-seen-host"], addr.to_string().as_str());
    assert_eq!(gw.counts(), (1, vec![1]));
    drop(resp);
    eventually("disconnected", (0, vec![0]), || gw.counts()).await;
}

/// Slow requests sent at the same time go to different instances, and the
/// counts are back at zero when they are done.
#[tokio::test]
async fn least_connections_spreads_slow_requests() {
    let (a, a_addr) = Upstream::spawn(false).await;
    let (b, b_addr) = Upstream::spawn(false).await;
    let gw = Gateway::start(vec![plain("a", a_addr), plain("b", b_addr)], None).await;
    let hits = || (a.hits.load(Ordering::SeqCst), b.hits.load(Ordering::SeqCst));
    let requests: Vec<_> = (1..=4)
        .map(|_| {
            let handler = gw.handler.clone();
            let req = gw.get("/slow");
            tokio::spawn(async move { handler.handle(req).await })
        })
        .collect();
    eventually("all sent", 4, || hits().0 + hits().1).await;
    assert_eq!(hits(), (2, 2), "two requests each");
    assert_eq!(gw.instances(), [2, 2]);
    assert_eq!(gw.handler.in_flight_requests(), 4);
    a.release.cancel();
    b.release.cancel();
    for request in requests {
        let resp = within(request).await.unwrap().unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.into_body().collect().await.unwrap().to_bytes(), "{}");
    }
    assert_eq!(gw.instances(), [0, 0]);
    assert_eq!(gw.handler.in_flight_requests(), 0);
    assert_eq!(gw.requests.load(Ordering::Relaxed), 4, "the total stays");
}

/// Every kind of streamed response counts on its instance until its body ends,
/// with and without a middleware chain.
#[tokio::test]
async fn an_instance_is_released_when_the_body_ends() {
    for path in STREAMS {
        for chain in [None, Some(Chain::Pass)] {
            let case = format!("{path}, {chain:?}");
            let (upstream, addr) = Upstream::spawn(false).await;
            let gw = Gateway::start(vec![plain("u1", addr)], chain).await;
            let resp = gw.open_path(path, true).await;
            assert_eq!(gw.instances(), [1], "open, {case}");
            assert_eq!(gw.handler.in_flight_requests(), 1, "open, {case}");
            upstream.release.cancel();
            within(resp.into_body().collect()).await.unwrap();
            eventually(&format!("ended, {case}"), (0, vec![0]), || {
                (gw.handler.in_flight_requests(), gw.instances())
            })
            .await;
        }
    }
}

/// A client that goes away releases the instance, whether it leaves in the
/// middle of the body or before the upstream has answered.
#[tokio::test]
async fn an_instance_is_released_when_the_client_disconnects() {
    for http2 in [false, true] {
        for path in ["/download", "/pkg.Echo/Chat"] {
            let (_upstream, addr) = Upstream::spawn(false).await;
            let gw = Gateway::start(vec![plain("u1", addr)], None).await;
            let resp = gw.open_path(path, http2).await;
            assert_eq!(gw.instances(), [1], "{path}, http2: {http2}");
            drop(resp);
            eventually(&format!("{path}, http2: {http2}"), vec![0], || {
                gw.instances()
            })
            .await;
        }

        let (_upstream, addr) = Upstream::spawn(false).await;
        let gw = Arc::new(Gateway::start(vec![plain("u1", addr)], None).await);
        let sender = Arc::clone(&gw);
        let request = tokio::spawn(async move { sender.send("/slow", http2).await });
        eventually("waiting for the upstream", vec![1], || gw.instances()).await;
        request.abort();
        eventually("left before the answer", (0, vec![0]), || {
            (gw.handler.in_flight_requests(), gw.instances())
        })
        .await;
    }
}

/// The `octopus_active_connections` metric goes back to zero after a request
/// that is answered, that the client gives up on before the upstream answers,
/// or whose upstream cannot be worked out from its host.
#[tokio::test]
async fn the_active_connections_metric_returns_to_zero() {
    let (upstream, addr) = Upstream::spawn(false).await;
    let gw = Gateway::start(vec![plain("u1", addr)], None).await;
    gw.router
        .add_route(
            RouteBuilder::new()
                .method(http::Method::GET)
                .path("/by-host")
                .upstream_name("unused")
                .convention(Some(octopus_router::Convention {
                    base_suffix: ".example.cloud".into(),
                    roles: vec![octopus_router::LabelRole::Namespace],
                    default_service: Some("api".into()),
                    port: 80,
                    script: None,
                    backend: octopus_router::BackendStrategy::default(),
                    route_rules: vec![],
                }))
                .build()
                .unwrap(),
        )
        .unwrap();
    let metrics = gw.handler.metrics_collector();
    let start = |path: &str| {
        let handler = gw.handler.clone();
        let req = Request::get(format!("http://gateway.test{path}"))
            .body(Full::<Bytes>::default())
            .unwrap();
        tokio::spawn(async move { handler.handle(req).await })
    };

    assert!(within(start("/by-host")).await.unwrap().is_err());
    assert_eq!(metrics.active_connections(), 0, "no upstream for the host");

    let request = start("/slow");
    eventually("waiting", 1, || metrics.active_connections()).await;
    request.abort();
    assert!(request.await.unwrap_err().is_cancelled());
    assert_eq!(metrics.active_connections(), 0, "the client left");

    let request = start("/slow");
    eventually("waiting again", 1, || metrics.active_connections()).await;
    upstream.release.cancel();
    let resp = within(request).await.unwrap().unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(metrics.active_connections(), 0, "answered");
}

/// A middleware that answers itself, fails, or sends the request again leaves
/// only what the client is still reading on the instance.
#[tokio::test]
async fn an_instance_is_released_when_a_middleware_drops_the_response() {
    for path in STREAMS {
        for (chain, open) in [(Chain::Replace, 0), (Chain::Fail, 0), (Chain::Retry, 1)] {
            let (_upstream, addr) = Upstream::spawn(false).await;
            let gw = Gateway::start(vec![plain("u1", addr)], Some(chain)).await;
            let result = gw.handler.handle(gw.get(path)).await;
            assert_eq!(gw.instances(), [open], "{path}, {chain:?}");
            drop(result);
            assert_eq!(gw.instances(), [0], "dropped, {path}, {chain:?}");
            assert_eq!(gw.handler.in_flight_requests(), 0, "{path}, {chain:?}");
        }
    }
}

/// A response read into memory has nothing left to do upstream, so it stops
/// counting before the client gets it.
#[tokio::test]
async fn a_buffered_response_is_not_counted() {
    let (upstream, addr) = Upstream::spawn(false).await;
    let gw = Gateway::start_with(vec![plain("u1", addr)], None, |handler| {
        handler.set_response_streaming(false);
    })
    .await;
    let handler = gw.handler.clone();
    let req = gw.get("/download");
    let request = tokio::spawn(async move { handler.handle(req).await });
    eventually("reading the body", 1, || {
        upstream.open.load(Ordering::SeqCst)
    })
    .await;
    assert_eq!(gw.instances(), [1]);
    upstream.release.cancel();
    let resp = within(request).await.unwrap().unwrap();
    assert_eq!(gw.instances(), [0]);
    assert_eq!(gw.handler.in_flight_requests(), 1, "not sent yet");
    drop(resp);
    assert_eq!(gw.handler.in_flight_requests(), 0);
}

/// Retries count once, and a request that ends in an error or a timeout is
/// not counted afterwards.
#[tokio::test]
async fn an_instance_is_released_after_retries_errors_and_timeouts() {
    let (upstream, addr) = Upstream::spawn(false).await;
    let gw = Gateway::start(vec![plain("u1", addr)], None).await;
    let handler = gw.handler.clone();
    let req = gw.get("/unavailable");
    let request = tokio::spawn(async move { handler.handle(req).await });
    let mut most = 0;
    while !request.is_finished() {
        most = most.max(gw.instances()[0]);
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    let resp = request.await.unwrap().unwrap();
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(upstream.hits.load(Ordering::SeqCst) > 1, "retried");
    assert_eq!(most, 1, "counted once across the attempts");
    drop(resp);
    assert_eq!(gw.instances(), [0], "retried");

    gw.router
        .add_route(
            RouteBuilder::new()
                .method(http::Method::POST)
                .path("/slow")
                .upstream_name("up")
                .timeout(Some(Duration::from_millis(100)))
                .build()
                .unwrap(),
        )
        .unwrap();
    let timed_out = Request::post("/slow").body(Full::default()).unwrap();
    let mut deadline = gw.get("/slow");
    *deadline.method_mut() = http::Method::POST;
    let headers = deadline.headers_mut();
    headers.insert(header::CONTENT_TYPE, "application/grpc".parse().unwrap());
    headers.insert("grpc-timeout", "100m".parse().unwrap());
    for (case, req) in [("timeout", timed_out), ("gRPC deadline", deadline)] {
        let _ = within(gw.handler.handle(req)).await.unwrap();
        assert_eq!(gw.instances(), [0], "{case}");
        assert_eq!(gw.handler.in_flight_requests(), 0, "{case}");
    }

    let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = closed.local_addr().unwrap();
    drop(closed);
    let gw = Gateway::start(vec![plain("u1", addr)], None).await;
    for path in ["/json", "/download", "/pkg.Echo/Chat"] {
        let _ = gw.handler.handle(gw.get(path)).await;
        assert_eq!(gw.instances(), [0], "unreachable, {path}");
        assert_eq!(gw.handler.in_flight_requests(), 0, "unreachable, {path}");
    }
}

/// A WebSocket counts on its instance until it closes.
#[tokio::test]
async fn an_instance_is_released_when_a_websocket_closes() {
    let (_upstream, addr) = Upstream::spawn(false).await;
    let gw = Gateway::start(vec![plain("u1", addr)], None).await;
    let url = format!("ws://{}/ws", gw.addr);
    let (socket, _) = within(tokio_tungstenite::connect_async(url)).await.unwrap();
    assert_eq!(gw.instances(), [1]);
    let handler = &gw.handler;
    let counts = || {
        (
            handler.in_flight_requests(),
            handler.active_ws_connections(),
        )
    };
    assert_eq!(counts(), (1, 1));
    drop(socket);
    eventually("closed", ((0, 0), vec![0]), || (counts(), gw.instances())).await;
}
