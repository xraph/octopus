//! Shared harness for the body streaming tests: a mock upstream that drains
//! and fingerprints request bodies and can answer with a generated body, a
//! gateway started from YAML, and generated (never stored) bodies.

#![allow(dead_code)]

use bytes::Bytes;
use futures::stream;
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::body::{Frame, Incoming};
use octopus_runtime::ServerBuilder;
use std::collections::hash_map::DefaultHasher;
use std::convert::Infallible;
use std::hash::Hasher;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};

/// Chunk size of generated bodies.
pub const CHUNK: usize = 64 * 1024;

pub fn free_port() -> SocketAddr {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
}

/// Connect until the listener accepts, so the test never races `run`.
pub async fn wait_for(addr: SocketAddr) {
    for _ in 0..200 {
        if TcpStream::connect(addr).await.is_ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("{addr} never started accepting");
}

/// What the mock upstream saw.
#[derive(Clone, Default)]
pub struct Upstream {
    pub addr: Option<SocketAddr>,
    /// Requests that reached the upstream.
    pub hits: Arc<AtomicUsize>,
    /// Requests whose body the upstream read to the end.
    pub completed: Arc<AtomicUsize>,
    /// (bytes, fingerprint) of the last completed body.
    pub last: Arc<Mutex<Option<(u64, u64)>>>,
    /// Trailers of the last request that sent any.
    pub last_trailers: Arc<Mutex<Option<http::HeaderMap>>>,
    /// Headers of the last request, as the gateway sent them.
    pub last_headers: Arc<Mutex<Option<http::HeaderMap>>>,
}

impl Upstream {
    pub fn addr(&self) -> SocketAddr {
        self.addr.unwrap()
    }
    pub fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }
    pub fn completed(&self) -> usize {
        self.completed.load(Ordering::SeqCst)
    }
    pub fn last(&self) -> Option<(u64, u64)> {
        *self.last.lock().unwrap()
    }
    pub fn last_trailers(&self) -> Option<http::HeaderMap> {
        self.last_trailers.lock().unwrap().clone()
    }
    pub fn last_headers(&self) -> Option<http::HeaderMap> {
        self.last_headers.lock().unwrap().clone()
    }
}

/// Start a mock upstream. It drains every request body, fingerprinting it as
/// it goes, then answers with the status in `x-upstream-status` (default
/// 200) after the delay in `x-upstream-delay-ms` (default none). The response
/// body is `"<bytes> <fingerprint>"`, or, when `x-upstream-respond-chunks: N`
/// is set, a generated body of `N` chunks (see [`generated_body`]) with the
/// content type in `x-upstream-content-type` (default
/// `application/octet-stream`), sent with a `Content-Length` when
/// `x-upstream-respond-sized` is set and chunked otherwise.
pub async fn spawn_upstream() -> Upstream {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut up = Upstream {
        addr: Some(listener.local_addr().unwrap()),
        ..Default::default()
    };
    let state = up.clone();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let state = state.clone();
            tokio::spawn(async move {
                let service = hyper::service::service_fn(move |req: http::Request<Incoming>| {
                    let state = state.clone();
                    async move { Ok::<_, Infallible>(serve(state, req).await) }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    up.addr = Some(up.addr());
    up
}

async fn serve(
    state: Upstream,
    req: http::Request<Incoming>,
) -> http::Response<BoxBody<Bytes, Infallible>> {
    state.hits.fetch_add(1, Ordering::SeqCst);
    *state.last_headers.lock().unwrap() = Some(req.headers().clone());
    let header = |name: &str| {
        req.headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok())
    };
    let status = header("x-upstream-status").unwrap_or(200) as u16;
    let delay = header("x-upstream-delay-ms").map(Duration::from_millis);
    let respond_chunks = header("x-upstream-respond-chunks").map(|n| n as usize);
    let respond_sized = req.headers().contains_key("x-upstream-respond-sized");
    let content_type = req
        .headers()
        .get("x-upstream-content-type")
        .cloned()
        .unwrap_or_else(|| http::HeaderValue::from_static("application/octet-stream"));

    let mut body = req.into_body();
    let mut hasher = DefaultHasher::new();
    let mut bytes = 0u64;
    while let Some(frame) = body.frame().await {
        match frame {
            Ok(frame) => {
                if let Some(data) = frame.data_ref() {
                    hasher.write(data);
                    bytes += data.len() as u64;
                } else if let Some(trailers) = frame.trailers_ref() {
                    *state.last_trailers.lock().unwrap() = Some(trailers.clone());
                }
            }
            Err(_) => {
                // Truncated body: the gateway aborted the stream.
                return http::Response::builder()
                    .status(400)
                    .body(Full::new(Bytes::from_static(b"truncated")).boxed())
                    .unwrap();
            }
        }
    }
    let fingerprint = hasher.finish();
    state.completed.fetch_add(1, Ordering::SeqCst);
    *state.last.lock().unwrap() = Some((bytes, fingerprint));

    if let Some(delay) = delay {
        tokio::time::sleep(delay).await;
    }
    if let Some(chunks) = respond_chunks {
        let mut builder = http::Response::builder()
            .status(status)
            .header(http::header::CONTENT_TYPE, content_type);
        if respond_sized {
            builder = builder.header(http::header::CONTENT_LENGTH, chunks * CHUNK);
        }
        return builder.body(generated_body(chunks).boxed()).unwrap();
    }
    http::Response::builder()
        .status(status)
        .body(Full::new(Bytes::from(format!("{bytes} {fingerprint}"))).boxed())
        .unwrap()
}

/// The `n`th chunk of a generated body: a cheap, position-dependent pattern,
/// so a dropped, duplicated or reordered chunk changes the fingerprint.
pub fn chunk(n: usize) -> Bytes {
    let mut buf = vec![0u8; CHUNK];
    let seed = (n as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    for (i, word) in buf.chunks_mut(8).enumerate() {
        word.copy_from_slice(&(seed ^ i as u64).to_le_bytes());
    }
    Bytes::from(buf)
}

/// Fingerprint of a generated body of `chunks` chunks, as the upstream
/// computes it.
pub fn fingerprint(chunks: usize) -> u64 {
    let mut hasher = DefaultHasher::new();
    for n in 0..chunks {
        hasher.write(&chunk(n));
    }
    hasher.finish()
}

/// A generated body of `chunks` chunks, produced lazily (never held whole).
/// Its length is unknown to the transport, so HTTP/1.1 sends it chunked
/// unless the request sets `Content-Length`.
pub fn generated_body(
    chunks: usize,
) -> StreamBody<impl futures::Stream<Item = Result<Frame<Bytes>, Infallible>> + Send + 'static> {
    StreamBody::new(stream::iter((0..chunks).map(|n| Ok(Frame::data(chunk(n))))))
}

/// A running gateway.
pub struct Gateway {
    pub addr: SocketAddr,
    shutdown: octopus_runtime::ShutdownSignal,
    run: tokio::task::JoinHandle<octopus_core::Result<()>>,
}

impl Gateway {
    /// Start a gateway with `gateway_extra` appended to its `gateway:` block
    /// (indented two spaces) and `routes` as its routes, all to `upstream`.
    pub async fn start(upstream: SocketAddr, gateway_extra: &str, routes: &str) -> Self {
        Self::start_draining(upstream, "1s", gateway_extra, routes).await
    }

    /// [`start`](Self::start) with a `shutdown_timeout` other than one second.
    pub async fn start_draining(
        upstream: SocketAddr,
        shutdown_timeout: &str,
        gateway_extra: &str,
        routes: &str,
    ) -> Self {
        let addr = free_port();
        let yaml = format!(
            r#"
gateway:
  listen: "{addr}"
  shutdown_timeout: {shutdown_timeout}
  pre_stop_delay: 0s
{gateway_extra}
upstreams:
  - name: up
    instances:
      - {{id: u1, host: "{host}", port: {port}}}
routes:
{routes}
"#,
            host = upstream.ip(),
            port = upstream.port(),
        );
        let cfg = octopus_config::load_str(&yaml, octopus_config::ConfigFormat::Yaml)
            .unwrap_or_else(|e| panic!("config: {e}\n{yaml}"));
        let server = ServerBuilder::new()
            .config(cfg)
            .enable_farp(false)
            .enable_plugins(false)
            .build()
            .await
            .unwrap();
        let shutdown = server.shutdown_signal();
        let run = tokio::spawn(async move { server.run().await });
        wait_for(addr).await;
        Self {
            addr,
            shutdown,
            run,
        }
    }

    /// Tell the gateway to shut down, without waiting for it.
    pub fn begin_shutdown(&self) {
        self.shutdown.trigger();
    }

    /// Whether the gateway has shut down.
    pub fn is_stopped(&self) -> bool {
        self.run.is_finished()
    }

    /// Wait up to `limit` for a gateway that was told to shut down.
    pub async fn stopped(self, limit: Duration) {
        tokio::time::timeout(limit, self.run)
            .await
            .unwrap_or_else(|_| panic!("the gateway was still running after {limit:?}"))
            .unwrap()
            .unwrap();
    }

    pub async fn stop(self) {
        self.shutdown.trigger();
        let _ = tokio::time::timeout(Duration::from_secs(10), self.run).await;
    }
}

/// A hyper HTTP/1.1 client for any request body.
pub fn client<B>(
) -> hyper_util::client::legacy::Client<hyper_util::client::legacy::connect::HttpConnector, B>
where
    B: http_body::Body + Send + 'static + Unpin,
    B::Data: Send,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new()).build_http()
}

/// Send a request; return the status and the response body as text.
pub async fn send<B>(req: http::Request<B>) -> (u16, String)
where
    B: http_body::Body + Send + 'static + Unpin,
    B::Data: Send,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let resp = client::<B>().request(req).await.expect("request");
    let status = resp.status().as_u16();
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&body).into_owned())
}

/// What a client received, without keeping the body.
pub struct Received {
    pub status: u16,
    pub headers: http::HeaderMap,
    /// Body bytes, and their fingerprint as [`fingerprint`] computes it.
    pub bytes: u64,
    pub fingerprint: u64,
    /// The body ended with an error (cut off) rather than at its end.
    pub truncated: bool,
}

/// Send a request and drain the response body frame by frame, fingerprinting
/// it, so even a huge body is never held.
pub async fn download<B>(req: http::Request<B>) -> Received
where
    B: http_body::Body + Send + 'static + Unpin,
    B::Data: Send,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let resp = client::<B>().request(req).await.expect("request");
    let status = resp.status().as_u16();
    let headers = resp.headers().clone();
    let mut body = resp.into_body();
    let mut hasher = DefaultHasher::new();
    let mut bytes = 0u64;
    let mut truncated = false;
    while let Some(frame) = body.frame().await {
        match frame {
            Ok(frame) => {
                if let Some(data) = frame.data_ref() {
                    hasher.write(data);
                    bytes += data.len() as u64;
                }
            }
            Err(_) => {
                truncated = true;
                break;
            }
        }
    }
    Received {
        status,
        headers,
        bytes,
        fingerprint: hasher.finish(),
        truncated,
    }
}
