//! An instance whose circuit breaker is open gets no requests while another
//! instance of the upstream can take them, and clients see an error only when
//! none can.
//!
//! Each test sends real requests through a gateway to instances that fail,
//! hang or answer as told.

use bytes::Bytes;
use http::{header, Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Either, Full};
use hyper::body::Incoming;
use hyper_util::client::legacy::{connect::HttpConnector, Client};
use hyper_util::rt::{TokioExecutor, TokioIo};
use octopus_core::types::LoadBalanceStrategy;
use octopus_core::{UpstreamCluster, UpstreamInstance};
use octopus_health::{CircuitBreaker, CircuitBreakerConfig, CircuitState};
use octopus_proxy::{HttpClient, HttpProxy, ProxyConfig};
use octopus_router::{RouteBuilder, Router};
use octopus_runtime::RequestHandler;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::TcpListener;

const POLICIES: [LoadBalanceStrategy; 5] = [
    LoadBalanceStrategy::RoundRobin,
    LoadBalanceStrategy::WeightedRoundRobin,
    LoadBalanceStrategy::Random,
    LoadBalanceStrategy::LeastConnections,
    LoadBalanceStrategy::IpHash,
];

/// How long a circuit stays open in the tests that wait for it.
const SHORT: Duration = Duration::from_millis(200);
/// And in those where it must not end.
const LONG: Duration = Duration::from_secs(600);

#[derive(Clone, Copy, Debug)]
enum Mode {
    Answer,
    /// Close the connection without an answer.
    Fail,
    /// Take the request and never answer.
    Hang,
}

/// An upstream instance that does as its mode says.
#[derive(Clone)]
struct Instance {
    id: &'static str,
    addr: SocketAddr,
    mode: Arc<Mutex<Mode>>,
    hits: Arc<AtomicUsize>,
}

impl Instance {
    async fn spawn(id: &'static str, mode: Mode) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let instance = Self {
            id,
            addr: listener.local_addr().unwrap(),
            mode: Arc::new(Mutex::new(mode)),
            hits: Arc::default(),
        };
        let serving = instance.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let instance = serving.clone();
                tokio::spawn(async move {
                    let service = hyper::service::service_fn(move |req| {
                        let instance = instance.clone();
                        async move { instance.serve(req).await }
                    });
                    let _ = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new())
                        .serve_connection_with_upgrades(TokioIo::new(stream), service)
                        .await;
                });
            }
        });
        instance
    }

    async fn serve(
        &self,
        mut req: Request<Incoming>,
    ) -> Result<Response<Full<Bytes>>, &'static str> {
        self.hits.fetch_add(1, Ordering::SeqCst);
        let mode = *self.mode.lock().unwrap();
        match mode {
            Mode::Answer => {}
            Mode::Fail => return Err("told to fail"),
            Mode::Hang => std::future::pending().await,
        }
        if octopus_protocols::is_websocket_upgrade(&req) {
            let mut resp = octopus_protocols::build_upgrade_response(&req).unwrap();
            resp.headers_mut()
                .insert("x-instance", self.id.parse().unwrap());
            let on_upgrade = hyper::upgrade::on(&mut req);
            tokio::spawn(async move { drop(on_upgrade.await) });
            return Ok(resp);
        }
        let kind = req.headers().get(header::ACCEPT).cloned();
        let kind = kind.or_else(|| req.headers().get(header::CONTENT_TYPE).cloned());
        let _ = req.into_body().collect().await;
        let mut resp = Response::new(Full::new(Bytes::from_static(b"ok")));
        if let Some(kind) = kind {
            resp.headers_mut().insert(header::CONTENT_TYPE, kind);
        }
        Ok(resp)
    }

    fn set(&self, mode: Mode) {
        *self.mode.lock().unwrap() = mode;
    }

    /// The requests that reached this instance since the last call.
    fn hits(&self) -> usize {
        self.hits.swap(0, Ordering::SeqCst)
    }

    fn upstream(&self) -> UpstreamInstance {
        UpstreamInstance::new(self.id, self.addr.ip().to_string(), self.addr.port())
    }
}

/// A gateway in front of upstream `up`, and clients that reuse their
/// connections to it, so that a test does not use up the machine's ports.
struct Gateway {
    addr: SocketAddr,
    http1: Client<HttpConnector, Full<Bytes>>,
    http2: Client<HttpConnector, Full<Bytes>>,
    proxy: Arc<HttpProxy>,
}

impl Gateway {
    async fn start(
        policy: LoadBalanceStrategy,
        instances: &[&Instance],
        open_timeout: Duration,
        stream_bodies: bool,
    ) -> Self {
        let mut cluster = UpstreamCluster::new("up");
        cluster.strategy = policy;
        for instance in instances {
            cluster.add_instance(instance.upstream());
        }
        let router = Arc::new(Router::new());
        router.register_upstream(cluster);
        for (method, path) in [
            (Method::POST, "/x"),
            (Method::GET, "/events"),
            (Method::GET, "/ws"),
            (Method::POST, "/pkg.Echo/Say"),
        ] {
            let route = RouteBuilder::new()
                .method(method)
                .path(path)
                .upstream_name("up");
            router.add_route(route.build().unwrap()).unwrap();
        }
        let config = ProxyConfig {
            enable_retry: false,
            ..ProxyConfig::default()
        };
        let breaker = CircuitBreaker::new(CircuitBreakerConfig {
            open_timeout,
            ..CircuitBreakerConfig::default()
        });
        let client = HttpClient::with_timeout(Duration::from_secs(30));
        let proxy =
            Arc::new(HttpProxy::new(client, config).with_circuit_breaker(Arc::new(breaker)));
        let mut handler = RequestHandler::with_features(
            router,
            Arc::clone(&proxy),
            Arc::default(),
            Vec::new().into(),
            None,
            Arc::new([]),
        );
        handler.set_body_streaming(stream_bodies, 1);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let handler = handler.clone();
                tokio::spawn(async move {
                    let service = hyper::service::service_fn(move |req: Request<Incoming>| {
                        let handler = handler.clone();
                        // As the server does with an error.
                        async move {
                            Ok::<_, Infallible>(handler.handle(req).await.unwrap_or_else(|e| {
                                let mut resp = Response::new(Either::Left(Full::default()));
                                *resp.status_mut() = e.to_status_code();
                                resp
                            }))
                        }
                    });
                    let _ = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new())
                        .serve_connection_with_upgrades(TokioIo::new(stream), service)
                        .await;
                });
            }
        });
        let mut client = Client::builder(TokioExecutor::new());
        Self {
            addr,
            http1: client.build_http(),
            http2: client.http2_only(true).build_http(),
            proxy,
        }
    }

    fn state(&self, instance: &Instance) -> CircuitState {
        self.proxy.circuit_breaker().get_state(instance.id)
    }

    /// Fail real requests to `instance` until its circuit opens.
    async fn open(&self, instance: &Instance) {
        for _ in 0..10 {
            assert_eq!(self.state(instance), CircuitState::Closed);
            let req = Request::get("/x").body(Full::default()).unwrap();
            self.proxy
                .proxy_with_retry(req, &instance.upstream())
                .await
                .unwrap_err();
        }
        assert_eq!(self.state(instance), CircuitState::Open);
        instance.hits();
    }

    async fn post(&self) -> StatusCode {
        self.request().await
    }

    /// One request, for a task of its own.
    fn request(&self) -> impl std::future::Future<Output = StatusCode> + Send + 'static {
        let req = Request::post(format!("http://{}/x", self.addr))
            .body(Full::new(Bytes::from_static(b"hello")))
            .unwrap();
        let sent = send(self.http1.clone(), req);
        async move {
            let resp = sent.await;
            let status = resp.status();
            // Read to the end, or the connection is not used again.
            let _ = resp.into_body().collect().await;
            status
        }
    }

    /// Open a stream of that kind; return the response head.
    async fn stream(&self, kind: &str) -> Response<Incoming> {
        let client = if kind == "grpc" {
            &self.http2
        } else {
            &self.http1
        };
        send(client.clone(), stream_request(kind, self.addr)).await
    }

    /// Send `count` requests one after the other; return how many got `200`.
    async fn served(&self, count: usize) -> usize {
        let mut served = 0;
        for _ in 0..count {
            served += usize::from(self.post().await == StatusCode::OK);
        }
        served
    }
}

async fn send(
    client: Client<HttpConnector, Full<Bytes>>,
    req: Request<Full<Bytes>>,
) -> Response<Incoming> {
    tokio::time::timeout(Duration::from_secs(10), client.request(req))
        .await
        .expect("answered within 10s")
        .unwrap()
}

/// Wait until `done` holds.
async fn until(what: &str, done: impl Fn() -> bool) {
    for _ in 0..500 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("not within 5s: {what}");
}

/// Whatever the policy, wherever the broken instance is listed and however
/// the body is sent. Before, half of the requests got a `502` with
/// `round_robin`, `weighted_round_robin` and `random`, and all of them with
/// `least_connections` and `ip_hash` when the broken instance came first.
#[tokio::test]
async fn requests_go_to_the_instance_that_works() {
    for policy in POLICIES {
        for broken_first in [true, false] {
            for stream_bodies in [false, true] {
                let what = format!("{policy:?}, first {broken_first}, stream {stream_bodies}");
                let good = Instance::spawn("good", Mode::Answer).await;
                let bad = Instance::spawn("bad", Mode::Fail).await;
                let order = if broken_first {
                    [&bad, &good]
                } else {
                    [&good, &bad]
                };
                let gw = Gateway::start(policy, &order, LONG, stream_bodies).await;
                gw.open(&bad).await;
                assert_eq!(gw.served(20).await, 20, "{what}");
                assert_eq!((good.hits(), bad.hits()), (20, 0), "{what}");
            }
        }
    }
}

/// With every circuit open there is nothing to send to: `503`, unsent.
#[tokio::test]
async fn unavailable_only_when_every_circuit_is_open() {
    for stream_bodies in [false, true] {
        let a = Instance::spawn("a", Mode::Fail).await;
        let b = Instance::spawn("b", Mode::Fail).await;
        let gw = Gateway::start(POLICIES[0], &[&a, &b], LONG, stream_bodies).await;
        gw.open(&a).await;
        assert_eq!(gw.post().await, StatusCode::BAD_GATEWAY, "b was asked");
        assert_eq!((a.hits(), b.hits()), (0, 1));
        gw.proxy.circuit_breaker().reset(b.id);
        gw.open(&b).await;
        assert_eq!(gw.post().await, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!((a.hits(), b.hits()), (0, 0));
    }
}

/// An instance that is still broken when its circuit goes half-open costs a
/// few requests and is left alone again. Once it works it gets its share back.
#[tokio::test]
async fn a_circuit_that_failed_its_probes_can_still_recover() {
    let good = Instance::spawn("good", Mode::Answer).await;
    let bad = Instance::spawn("bad", Mode::Fail).await;
    let gw = Gateway::start(POLICIES[0], &[&bad, &good], SHORT, false).await;
    gw.open(&bad).await;
    for _ in 0..2 {
        tokio::time::sleep(SHORT).await;
        // Three failures of five probes are enough to know.
        while gw.post().await == StatusCode::OK {}
        assert_eq!(gw.state(&bad), CircuitState::HalfOpen);
        gw.served(4).await;
        assert_eq!(bad.hits(), 3);
        assert_eq!(gw.state(&bad), CircuitState::Open);
    }

    bad.set(Mode::Answer);
    tokio::time::sleep(SHORT).await;
    assert_eq!(gw.served(10).await, 10);
    assert_eq!(gw.state(&bad), CircuitState::Closed);
    good.hits();
    bad.hits();
    assert_eq!(gw.served(20).await, 20);
    assert_eq!((good.hits(), bad.hits()), (10, 10));
}

/// Requests that race for the probes of a half-open circuit: five get them,
/// and the others go to the other instance rather than fail. The probes of
/// clients that leave are free again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn requests_that_lose_the_race_for_a_probe_go_elsewhere() {
    for policy in POLICIES {
        let good = Instance::spawn("good", Mode::Answer).await;
        let bad = Instance::spawn("bad", Mode::Fail).await;
        let gw = Gateway::start(policy, &[&bad, &good], SHORT, false).await;
        gw.open(&bad).await;
        bad.set(Mode::Hang);
        tokio::time::sleep(SHORT).await;

        let mut requests = tokio::task::JoinSet::new();
        for _ in 0..60 {
            requests.spawn(gw.request());
        }
        for _ in 0..55 {
            let status = requests.join_next().await.unwrap().unwrap();
            assert_eq!(status, StatusCode::OK, "{policy:?}");
        }
        until("five probes", || bad.hits.load(Ordering::SeqCst) == 5).await;
        assert_eq!((good.hits(), bad.hits()), (55, 5), "{policy:?}");
        assert_eq!(gw.state(&bad), CircuitState::HalfOpen);
        assert!(!gw.proxy.is_available(&bad.upstream()));

        requests.shutdown().await;
        until("probes given back", || {
            gw.proxy.is_available(&bad.upstream())
        })
        .await;
        bad.set(Mode::Answer);
        // `random` may take a while to have sent it five.
        for _ in 0..200 {
            if gw.state(&bad) == CircuitState::Closed {
                break;
            }
            assert_eq!(gw.post().await, StatusCode::OK, "{policy:?}");
        }
        assert_eq!(gw.state(&bad), CircuitState::Closed, "{policy:?}");
    }
}

fn stream_request(kind: &str, addr: SocketAddr) -> Request<Full<Bytes>> {
    match kind {
        "sse" => Request::get(format!("http://{addr}/events"))
            .header(header::ACCEPT, "text/event-stream")
            .body(Full::default()),
        "grpc" => Request::post(format!("http://{addr}/pkg.Echo/Say"))
            .version(http::Version::HTTP_2)
            .header(header::CONTENT_TYPE, "application/grpc")
            .body(Full::new(Bytes::from_static(b"\0\0\0\0\0"))),
        _ => Request::get(format!("http://{addr}/ws"))
            .header(header::CONNECTION, "Upgrade")
            .header(header::UPGRADE, "websocket")
            .header(header::SEC_WEBSOCKET_VERSION, "13")
            .header(header::SEC_WEBSOCKET_KEY, "dGhlIHNhbXBsZSBub25jZQ==")
            .body(Full::default()),
    }
    .unwrap()
}

/// SSE, gRPC and WebSockets pass an open circuit over too. They do not report
/// to the breaker, so with no other instance they try this one all the same.
#[tokio::test]
async fn streams_pass_an_open_circuit_over() {
    for kind in ["sse", "grpc", "ws"] {
        for policy in POLICIES {
            let good = Instance::spawn("good", Mode::Answer).await;
            let bad = Instance::spawn("bad", Mode::Fail).await;
            let gw = Gateway::start(policy, &[&bad, &good], LONG, false).await;
            gw.open(&bad).await;
            for _ in 0..5 {
                let status = gw.stream(kind).await.status();
                assert!(
                    status.is_success() || status == StatusCode::SWITCHING_PROTOCOLS,
                    "{kind}, {policy:?}: {status}"
                );
            }
            assert_eq!((good.hits(), bad.hits()), (5, 0), "{kind}, {policy:?}");
        }

        let none = Gateway::start(POLICIES[0], &[], LONG, false).await;
        let status = none.stream(kind).await.status();
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{kind}");

        let only = Instance::spawn("only", Mode::Fail).await;
        let gw = Gateway::start(POLICIES[0], &[&only], LONG, false).await;
        gw.open(&only).await;
        gw.stream(kind).await;
        assert!(only.hits() >= 1, "{kind}: tried all the same");
        assert_eq!(gw.state(&only), CircuitState::Open, "{kind}");
    }
}

/// Streams alone never close a circuit, so an instance gets them again once
/// its timeout is over, or it would stay without any. While other requests
/// have taken all its probes, it does not.
#[tokio::test]
async fn streams_come_back_to_an_instance_that_is_due_for_a_test() {
    for kind in ["sse", "grpc", "ws"] {
        let good = Instance::spawn("good", Mode::Answer).await;
        let back = Instance::spawn("back", Mode::Fail).await;
        let gw = Gateway::start(POLICIES[0], &[&back, &good], SHORT, false).await;
        gw.open(&back).await;
        back.set(Mode::Answer);
        tokio::time::sleep(SHORT).await;
        for _ in 0..10 {
            gw.stream(kind).await;
        }
        assert_eq!((good.hits(), back.hits()), (5, 5), "{kind}");
        assert_eq!(gw.state(&back), CircuitState::Open, "{kind}: no probe");

        let probes: Vec<_> = (0..5)
            .map(|_| gw.proxy.admit(&back.upstream()).unwrap())
            .collect();
        for _ in 0..10 {
            gw.stream(kind).await;
        }
        assert_eq!((good.hits(), back.hits()), (10, 0), "{kind}");
        drop(probes);
        assert_eq!(gw.state(&back), CircuitState::HalfOpen);
        for _ in 0..10 {
            gw.stream(kind).await;
        }
        assert_eq!((good.hits(), back.hits()), (5, 5), "{kind}: probes free");
    }
}

/// One request that hangs does not keep an instance refused that answers all
/// the others.
#[tokio::test]
async fn a_slow_request_does_not_keep_a_recovered_instance_out() {
    let only = Instance::spawn("only", Mode::Fail).await;
    let gw = Gateway::start(POLICIES[0], &[&only], SHORT, false).await;
    gw.open(&only).await;
    tokio::time::sleep(SHORT).await;
    only.set(Mode::Hang);
    let slow = tokio::spawn(gw.request());
    until("the slow request", || only.hits.load(Ordering::SeqCst) == 1).await;
    only.set(Mode::Answer);
    assert_eq!(gw.served(20).await, 20);
    assert_eq!(gw.state(&only), CircuitState::Closed);
    slow.abort();
}
