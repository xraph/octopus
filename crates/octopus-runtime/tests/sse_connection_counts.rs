//! The gateway counts an SSE stream, on itself and on the upstream instance
//! that serves it, for as long as the stream is open and no longer.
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
use tokio::sync::Notify;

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

/// An SSE upstream. A stream sends one event and then stays open and silent
/// until the test releases it.
#[derive(Clone, Default)]
struct Upstream {
    hits: Arc<AtomicUsize>,
    /// Streams the gateway has not finished with.
    open: Arc<AtomicUsize>,
    release: Arc<Notify>,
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
            async move { Ok::<_, Infallible>(state.serve(&req)) }
        });
        let _ = hyper::server::conn::http1::Builder::new()
            .serve_connection(TokioIo::new(io), service)
            .await;
    }

    fn serve(&self, req: &Request<Incoming>) -> Response<UnsyncBoxBody<Bytes, Infallible>> {
        self.hits.fetch_add(1, Ordering::SeqCst);
        if req.uri().path() == "/json" {
            return Response::builder()
                .header(header::CONTENT_TYPE, "application/json")
                .body(Full::new(Bytes::from_static(b"{}")).boxed_unsync())
                .unwrap();
        }
        self.open.fetch_add(1, Ordering::SeqCst);
        let open = Open(Arc::clone(&self.open));
        let release = Arc::clone(&self.release);
        let events = futures::stream::unfold((true, open), move |(first, open)| {
            let release = Arc::clone(&release);
            async move {
                if first {
                    let event = Bytes::from_static(b"data: one\n\n");
                    return Some((Ok(Frame::data(event)), (false, open)));
                }
                release.notified().await;
                None
            }
        });
        let host = req.headers().get(header::HOST).cloned();
        let mut resp = Response::builder()
            .header(header::CONTENT_TYPE, "text/event-stream")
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
}

/// A gateway serving `GET /events` and `GET /json` from `instances`.
struct Gateway {
    addr: SocketAddr,
    handler: RequestHandler,
    router: Arc<Router>,
}

impl Gateway {
    async fn start(instances: Vec<UpstreamInstance>, chain: Option<Chain>) -> Self {
        let router = Arc::new(Router::new());
        let mut cluster = UpstreamCluster::new("up");
        cluster.strategy = LoadBalanceStrategy::LeastConnections;
        for instance in instances {
            cluster.add_instance(instance);
        }
        router.register_upstream(cluster);
        for path in ["/events", "/json"] {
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
        let client = HttpClient::with_timeout(Duration::from_secs(5));
        let chain: Vec<Arc<dyn Middleware>> = chain
            .into_iter()
            .map(|c| Arc::new(c) as Arc<dyn Middleware>)
            .collect();
        let handler = RequestHandler::with_features(
            Arc::clone(&router),
            Arc::new(HttpProxy::new(client, ProxyConfig::default())),
            Arc::default(),
            chain.into(),
            None,
            Arc::new([]),
        );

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

    fn get(&self, path: &str) -> Request<Full<Bytes>> {
        Request::get(format!("http://{}{path}", self.addr))
            .header(header::ACCEPT, "text/event-stream")
            .body(Full::default())
            .unwrap()
    }

    /// Open a stream and read its first event.
    async fn open(&self, http2: bool) -> Response<Incoming> {
        let client = Client::builder(TokioExecutor::new())
            .http2_only(http2)
            .build_http();
        let mut resp = within(client.request(self.get("/events"))).await.unwrap();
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
        upstream.release.notify_waiters();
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
