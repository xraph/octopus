//! HTTP request handler

use crate::admin::AdminHandler;
use crate::lifecycle::LifecycleState;
use crate::probes::{self, ProbeRoutes};
use crate::redirect::RedirectRewrite;
use arc_swap::ArcSwap;
use bytes::Bytes;
use http::{Request, Response, StatusCode};
use http_body_util::{BodyExt, Either, Full};
use hyper::body::Incoming;
use octopus_core::middleware::{LiveBody, Middleware, WebSocketRequest};
use octopus_core::{Error, Result, UpstreamCluster, UpstreamInstance};
use octopus_farp::FarpApiHandler;
use octopus_health::{CircuitBreaker, HealthTracker};
use octopus_metrics::{ActivityLog, MetricsCollector, RequestOutcome};
use octopus_plugin_runtime::PluginManager;
use octopus_protocols::ProtocolHandler;
use octopus_proxy::{HttpProxy, StreamOutcome, StreamingBody};
use octopus_router::{
    gateway_scoped_upstream, BackendStrategy, Convention, ConventionTarget, PathRewrite, Route,
    Router, VirtualGatewayIndex,
};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Instant;
use tracing::{debug, error, info, warn};

/// Body type. Left is a plain buffered body; Right streams from the upstream,
/// or is counted until it has been sent, as every body that
/// [`RequestHandler::handle`] returns for a counted request is.
pub type Body = Either<Full<Bytes>, StreamedBody>;

/// A response body on its way to the client, frame by frame: an upstream's as
/// it arrives, or one the gateway already holds.
///
/// It carries the request's place in the counts, given up when the body ends
/// or is dropped, whichever comes first. That covers a client that disconnects
/// and a middleware that discards the response.
#[derive(Debug)]
pub struct StreamedBody {
    source: BodySource,
    /// The request on its upstream instance.
    connection: Option<InstanceConnection>,
    /// The request in the gateway's in-flight count.
    in_flight: Option<CountGuard>,
}

#[derive(Debug)]
enum BodySource {
    Upstream(Incoming),
    Buffered(Full<Bytes>),
}

impl StreamedBody {
    fn new(source: BodySource) -> Self {
        Self {
            source,
            connection: None,
            in_flight: None,
        }
    }
}

impl http_body::Body for StreamedBody {
    type Data = Bytes;
    type Error = hyper::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<std::result::Result<http_body::Frame<Bytes>, hyper::Error>>> {
        let frame = std::task::ready!(match &mut self.source {
            BodySource::Upstream(incoming) => Pin::new(incoming).poll_frame(cx),
            BodySource::Buffered(full) => Pin::new(full)
                .poll_frame(cx)
                .map_err(|never| match never {}),
        });
        if !matches!(frame, Some(Ok(_))) {
            self.connection = None;
            self.in_flight = None;
        }
        Poll::Ready(frame)
    }

    fn is_end_stream(&self) -> bool {
        match &self.source {
            BodySource::Upstream(incoming) => incoming.is_end_stream(),
            BodySource::Buffered(full) => full.is_end_stream(),
        }
    }

    fn size_hint(&self) -> http_body::SizeHint {
        match &self.source {
            BodySource::Upstream(incoming) => incoming.size_hint(),
            BodySource::Buffered(full) => full.size_hint(),
        }
    }
}

/// One more in a shared count, for as long as this value lives.
#[derive(Debug)]
struct CountGuard(Arc<AtomicUsize>);

impl CountGuard {
    fn new(count: &Arc<AtomicUsize>) -> Self {
        count.fetch_add(1, Ordering::Relaxed);
        Self(Arc::clone(count))
    }
}

impl Drop for CountGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// One request in the connection count of the upstream instance that serves
/// it, for as long as this value lives. Opened as soon as the instance is
/// selected, so the next selection sees it.
#[derive(Debug)]
struct InstanceConnection {
    instance: UpstreamInstance,
    /// An SSE stream or a WebSocket also has a count of its own.
    stream: Option<CountGuard>,
}

impl InstanceConnection {
    fn open(instance: &UpstreamInstance) -> Self {
        instance.increment_connections();
        Self {
            instance: instance.clone(),
            stream: None,
        }
    }

    /// [`open`](Self::open), counted in `active` too.
    fn open_stream(instance: &UpstreamInstance, active: &Arc<AtomicUsize>) -> Self {
        let mut connection = Self::open(instance);
        connection.stream = Some(CountGuard::new(active));
        connection
    }

    /// Keep counting until the body of `response` ends or is dropped. A body
    /// already read into memory is done with the upstream, so the count ends
    /// here.
    fn follow(self, response: &mut Response<Body>) {
        if let Either::Right(streamed) = response.body_mut() {
            streamed.connection = Some(self);
        }
    }
}

impl Drop for InstanceConnection {
    fn drop(&mut self) {
        self.instance.decrement_connections();
    }
}

/// One request in the active connections metric, for as long as this value
/// lives.
struct ActiveConnection(Arc<MetricsCollector>);

impl ActiveConnection {
    fn new(metrics: &Arc<MetricsCollector>) -> Self {
        metrics.increment_active_connections();
        Self(Arc::clone(metrics))
    }
}

impl Drop for ActiveConnection {
    fn drop(&mut self) {
        self.0.decrement_active_connections();
    }
}

/// Dispatch target for the QUIC listener.
///
/// An HTTP/3 request body arrives as a stream read from QUIC (see
/// `octopus_http3::RequestBody`), so it goes through the same generic `handle`
/// as every other transport: routing, auth, rate limiting, body limits,
/// streaming and proxying are identical.
#[async_trait::async_trait]
impl octopus_http3::H3Handler for RequestHandler {
    type Body = Body;

    async fn handle<B>(&self, req: Request<B>) -> Result<Response<Self::Body>>
    where
        B: http_body::Body<Data = Bytes> + Send + 'static,
        B::Error: std::fmt::Display,
    {
        RequestHandler::handle(self, req).await
    }
}

/// Create a buffered body from data
fn buffered(data: impl Into<Bytes>) -> Body {
    Either::Left(Full::new(data.into()))
}

/// Create a streaming body from an Incoming response
fn streaming(incoming: Incoming) -> Body {
    Either::Right(StreamedBody::new(BodySource::Upstream(incoming)))
}

/// Marks the placeholder response that stands in, while the middleware chain
/// runs, for a response whose body is being streamed from the upstream. The
/// number identifies the attempt that parked the body.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct StreamedResponseBody(u64);

/// Where a streamed upstream response body waits while its placeholder runs
/// back through the middleware chain: the attempt that parked it, and the body.
type ResponseSlot = Arc<std::sync::Mutex<Option<(u64, StreamedBody)>>>;

/// Turn the proxy's response into one the middleware chain can carry. A
/// buffered body passes as is; a streamed one is parked in `slot` (replacing
/// any earlier attempt's) and replaced by an empty placeholder tagged with
/// `attempt`.
fn park_streamed_body(
    response: Response<Body>,
    slot: &ResponseSlot,
    attempt: u64,
) -> Response<octopus_core::middleware::Body> {
    let (mut parts, body) = response.into_parts();
    match body {
        Either::Left(full) => Response::from_parts(parts, full),
        Either::Right(streamed) => {
            *slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((attempt, streamed));
            parts.extensions.insert(StreamedResponseBody(attempt));
            Response::from_parts(parts, Full::new(Bytes::new()))
        }
    }
}

/// Put a parked upstream body back on the response the chain returned.
///
/// Only the placeholder of the attempt that parked the body gets it back. A
/// response a middleware built itself carries no tag, so a parked body is
/// dropped with the slot (closing that upstream stream). A placeholder whose
/// body is gone (a middleware returned an earlier attempt's response) cannot
/// be completed and becomes a `502`.
fn reattach_streamed_body(
    response: Response<octopus_core::middleware::Body>,
    slot: &ResponseSlot,
) -> Response<Body> {
    let (mut parts, body) = response.into_parts();
    let Some(tag) = parts.extensions.remove::<StreamedResponseBody>() else {
        return Response::from_parts(parts, Either::Left(body));
    };
    let parked = slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    match parked {
        Some((attempt, streamed)) if attempt == tag.0 => {
            if http_body::Body::size_hint(&body).exact() != Some(0) {
                warn!(
                    "A middleware set a body on a streamed response; sending the upstream's body"
                );
            }
            Response::from_parts(parts, Either::Right(streamed))
        }
        _ => {
            error!(
                status = parts.status.as_u16(),
                "A middleware returned a streamed response whose body is no longer available"
            );
            let mut resp = Response::new(buffered(Bytes::from_static(b"Upstream error")));
            *resp.status_mut() = StatusCode::BAD_GATEWAY;
            resp.headers_mut().insert(
                http::header::CONTENT_TYPE,
                http::HeaderValue::from_static("text/plain"),
            );
            resp
        }
    }
}

/// How a proxied request is exchanged with its upstream. Chosen from the
/// request's head, and so by the client: it decides only what happens after
/// the host check and the middleware chain, which every kind goes through.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExchangeKind {
    /// An ordinary request.
    Http,
    /// A WebSocket upgrade.
    WebSocket,
    /// A request that accepts Server-Sent Events.
    Sse,
    /// A gRPC or gRPC-web call.
    Grpc,
}

impl ExchangeKind {
    fn of<B>(req: &Request<B>) -> Self {
        // A handshake is always a GET (RFC 6455 section 4.1), and the upstream
        // is always sent one. An upgrade on another method is ignored, since
        // the checks would judge a different request from the one sent (they
        // let any OPTIONS through, for CORS preflights).
        if req.method() == http::Method::GET && octopus_protocols::is_websocket_upgrade(req) {
            Self::WebSocket
        } else if req
            .headers()
            .get(http::header::ACCEPT)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.contains("text/event-stream"))
        {
            Self::Sse
        } else if octopus_protocols::GrpcHandler::is_grpc_request_raw(req) {
            Self::Grpc
        } else {
            Self::Http
        }
    }
}

/// The client's side of a WebSocket upgrade, kept out of the middleware chain
/// and taken once the upstream has accepted the connection.
type UpgradeSlot = Arc<std::sync::Mutex<Option<hyper::upgrade::OnUpgrade>>>;

/// Whether an upstream response is an open-ended stream of `content_type`. A
/// response that does not say what it is counts as what was asked for.
fn is_live_body(headers: &http::HeaderMap, content_type: &str) -> bool {
    headers.get(http::header::CONTENT_TYPE).is_none_or(|value| {
        value
            .as_bytes()
            .get(..content_type.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(content_type.as_bytes()))
    })
}

/// Process-wide Rhai engine for convention host-resolution scripts. Shared so
/// the AST cache persists across requests (scripts compile once).
fn host_script_engine() -> &'static octopus_scripting::RhaiEngine {
    static ENGINE: std::sync::OnceLock<octopus_scripting::RhaiEngine> = std::sync::OnceLock::new();
    ENGINE.get_or_init(octopus_scripting::RhaiEngine::new)
}

/// Bounded, TTL'd cache of `host` → resolved `ConventionTarget`, so the per-request
/// Rhai/label derivation runs once per host. Bounded capacity defends against
/// unbounded growth from random subdomains; the short TTL propagates CRD edits.
fn new_resolve_cache() -> moka::sync::Cache<String, ConventionTarget> {
    moka::sync::Cache::builder()
        .max_capacity(10_000)
        .time_to_live(std::time::Duration::from_secs(60))
        .build()
}

/// The peer socket address of the inbound connection, injected into request
/// extensions by the server's accept loop.
#[derive(Debug, Clone, Copy)]
pub struct ClientAddr(pub std::net::SocketAddr);

/// Whether a client IP may reach the admin surface. An empty allowlist permits
/// all; otherwise the client IP must be known and match one of the patterns.
fn admin_ip_allowed(
    allowed: &[octopus_middleware::IpPattern],
    client: Option<std::net::IpAddr>,
) -> bool {
    if allowed.is_empty() {
        return true;
    }
    match client {
        Some(ip) => allowed.iter().any(|p| p.matches(&ip)),
        None => false,
    }
}

/// Which traffic a listener serves.
///
/// With `admin.listen` unset there is one listener and it is `Combined`. With
/// it set, the gateway port (TCP and QUIC) is `Public` and the admin port is
/// `Private`. Health probes answer on every role.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListenerRole {
    /// Proxied traffic plus admin, FARP and metrics: the single-listener mode.
    Combined,
    /// Proxied traffic only. Admin, FARP and metrics paths go through the
    /// router like any other path.
    Public,
    /// Admin, FARP and metrics only. Any other path answers 404.
    Private,
}

/// Default for [`RequestHandler::set_body_streaming`]'s buffer size: 1 MiB.
pub const DEFAULT_REQUEST_BUFFER_SIZE: usize = 1024 * 1024;

/// Paths served by the FARP handler, which reads request bodies in memory.
fn is_farp_path(path: &str) -> bool {
    path.starts_with("/_farp/v1")
        || path.starts_with("/__/farp")
        || path.starts_with("/__farp")
        || path.starts_with("/farp")
        || path == "/swagger"
        || path == "/docs"
        || path == "/redoc"
}

/// Body of the 404 the private listener returns for anything it does not serve.
const PRIVATE_NOT_FOUND_MESSAGE: &str =
    "the admin listener serves only admin, FARP, metrics and probe endpoints";

/// HTTP request handler
#[derive(Clone)]
pub struct RequestHandler {
    router: Arc<Router>,
    proxy: Arc<HttpProxy>,
    /// Requests handled since the start. Only ever goes up.
    request_count: Arc<AtomicUsize>,
    /// Requests being handled now: until the response body has been sent, or
    /// the WebSocket has closed. What a graceful shutdown waits for.
    in_flight: Arc<AtomicUsize>,
    admin_handler: AdminHandler,
    middleware_chain: Arc<[Arc<dyn Middleware>]>,
    farp_handler: Option<Arc<FarpApiHandler>>,
    protocol_handlers: Arc<[Arc<dyn ProtocolHandler>]>,
    metrics_collector: Arc<MetricsCollector>,
    activity_log: Arc<ActivityLog>,
    /// Active WebSocket connection count
    ws_active_count: Arc<AtomicUsize>,
    /// Active SSE connection count
    sse_active_count: Arc<AtomicUsize>,
    /// Auth provider registry (for admin auth)
    auth_registry: Option<Arc<octopus_auth::AuthProviderRegistry>>,
    /// Admin auth provider name
    admin_auth_provider: Option<String>,
    /// Admin IP allowlist (empty = all allowed); parsed IP/CIDR/range patterns.
    admin_allowed_ips: Vec<octopus_middleware::IpPattern>,
    /// Lifecycle state backing the health probes (None = probes disabled).
    lifecycle: Option<LifecycleState>,
    /// Resolved probe endpoint paths.
    probe_routes: ProbeRoutes,
    /// Whether to reject requests where `Host`/`:authority` disagrees with the
    /// negotiated TLS SNI (anti host-spoofing). Default `true`.
    enforce_sni_check: bool,
    /// Gateway-wide request limits, enforced before the body is read and as it
    /// is buffered or streamed (`None` = disabled).
    request_limits: Option<Arc<octopus_middleware::RequestLimits>>,
    /// Stream request bodies too large to buffer to the upstream instead of
    /// reading them into memory (`gateway.stream_request_bodies`).
    stream_request_bodies: bool,
    /// Largest body of known length that is still buffered, and so can be
    /// retried (`gateway.request_buffer_size`).
    request_buffer_size: usize,
    /// Stream upstream response bodies to the client unless a middleware
    /// needs them (`gateway.stream_response_bodies`).
    stream_response_bodies: bool,
    /// Bounded cache of `host` → resolved convention target (skips re-derivation).
    resolve_cache: moka::sync::Cache<String, ConventionTarget>,
    /// Keeps EndpointSlice-backed convention upstreams' pod instances live
    /// (`None` = no Kubernetes watcher; convention falls back to Service DNS).
    backend_watcher: Option<Arc<dyn octopus_core::BackendWatcher>>,
    /// Shared virtual gateway index (lock-free `load`), used to resolve a request's
    /// gateway by host — e.g. to answer gateway-level CORS preflight when no route
    /// matches. Empty unless wired from the k8s operator via [`Self::set_gateway_index`].
    gateway_index: Arc<ArcSwap<VirtualGatewayIndex>>,
    /// Which traffic this listener serves (default `Combined`).
    listener_role: ListenerRole,
}

/// Join a rewrite `prefix` onto the already prefix-stripped `rest` of a request
/// path, collapsing the seam to exactly one `/`.
///
/// This implements Gateway API `ReplacePrefixMatch` join semantics. A naive
/// `format!("{prefix}{rest}")` doubles the slash whenever `prefix` ends with `/`
/// and `rest` begins with `/` — exactly the common `replacePrefixMatch: "/"`
/// (full prefix strip) case, where `/example/public-config` would become
/// `//public-config`. Go `net/http` upstreams answer such non-clean paths with a
/// 301 to the cleaned path, which drops the gateway's external prefix and breaks
/// every non-root route. Collapsing the seam keeps the upstream path clean
/// (`/public-config`) and never yields an empty path.
fn join_prefix(prefix: &str, rest: &str) -> String {
    let base = prefix.trim_end_matches('/');
    let joined = match rest.strip_prefix('/') {
        Some(tail) => format!("{base}/{tail}"),
        None if rest.is_empty() => base.to_string(),
        None => format!("{base}/{rest}"),
    };
    if joined.is_empty() {
        "/".to_string()
    } else {
        joined
    }
}

impl std::fmt::Debug for RequestHandler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RequestHandler")
            .field("request_count", &self.request_count)
            .field("in_flight", &self.in_flight)
            .field("middleware_count", &self.middleware_chain.len())
            .field("protocol_handlers_count", &self.protocol_handlers.len())
            .finish()
    }
}

/// The per-request CORS extension the CORS middleware reads for a route or
/// virtual gateway override.
fn matched_route_cors(
    cors: &octopus_router::RouteCorsOverride,
) -> octopus_middleware::MatchedRouteCors {
    octopus_middleware::MatchedRouteCors {
        allowed_origins: cors.allowed_origins.clone(),
        allowed_methods: cors.allowed_methods.clone(),
        allowed_headers: cors.allowed_headers.clone(),
        allow_credentials: cors.allow_credentials,
        max_age: cors.max_age,
    }
}

impl RequestHandler {
    /// Create a new request handler
    pub fn new(
        router: Arc<Router>,
        proxy: Arc<HttpProxy>,
        request_count: Arc<AtomicUsize>,
    ) -> Self {
        let metrics_collector = Arc::new(MetricsCollector::new());
        let activity_log = Arc::new(ActivityLog::default());

        let admin_handler = AdminHandler::new(Arc::clone(&router), Arc::clone(&request_count));

        Self {
            router,
            proxy,
            request_count,
            in_flight: Arc::default(),
            admin_handler,
            middleware_chain: Arc::new([]), // Empty chain by default
            farp_handler: None,
            protocol_handlers: Arc::new([]),
            metrics_collector,
            activity_log,
            ws_active_count: Arc::new(AtomicUsize::new(0)),
            sse_active_count: Arc::new(AtomicUsize::new(0)),
            auth_registry: None,
            admin_auth_provider: None,
            admin_allowed_ips: Vec::new(),
            lifecycle: None,
            probe_routes: ProbeRoutes::default(),
            enforce_sni_check: true,
            request_limits: None,
            stream_request_bodies: true,
            request_buffer_size: DEFAULT_REQUEST_BUFFER_SIZE,
            stream_response_bodies: true,
            resolve_cache: new_resolve_cache(),
            gateway_index: Arc::new(ArcSwap::from_pointee(VirtualGatewayIndex::default())),
            backend_watcher: None,
            listener_role: ListenerRole::Combined,
        }
    }

    /// Create a new request handler with all features
    pub fn with_features(
        router: Arc<Router>,
        proxy: Arc<HttpProxy>,
        request_count: Arc<AtomicUsize>,
        middleware_chain: Arc<[Arc<dyn Middleware>]>,
        farp_handler: Option<Arc<FarpApiHandler>>,
        protocol_handlers: Arc<[Arc<dyn ProtocolHandler>]>,
    ) -> Self {
        let metrics_collector = Arc::new(MetricsCollector::new());
        let activity_log = Arc::new(ActivityLog::default());

        let farp_registry = farp_handler.as_ref().map(|h| Arc::clone(h.registry()));
        let farp_federation = farp_handler.as_ref().map(|h| Arc::clone(h.federation()));
        let farp_binding = farp_handler.as_ref().map(|h| h.binding_handle());
        let admin_handler = AdminHandler::with_all(
            Arc::clone(&router),
            Arc::clone(&request_count),
            None,
            None,
            None,
            Some(Arc::clone(&metrics_collector)),
            Some(Arc::clone(&activity_log)),
            farp_registry,
            farp_federation,
            farp_binding,
            None, // config
        );

        Self {
            router,
            proxy,
            request_count,
            in_flight: Arc::default(),
            admin_handler,
            middleware_chain,
            farp_handler,
            protocol_handlers,
            metrics_collector,
            activity_log,
            ws_active_count: Arc::new(AtomicUsize::new(0)),
            sse_active_count: Arc::new(AtomicUsize::new(0)),
            auth_registry: None,
            admin_auth_provider: None,
            admin_allowed_ips: Vec::new(),
            lifecycle: None,
            probe_routes: ProbeRoutes::default(),
            enforce_sni_check: true,
            request_limits: None,
            stream_request_bodies: true,
            request_buffer_size: DEFAULT_REQUEST_BUFFER_SIZE,
            stream_response_bodies: true,
            resolve_cache: new_resolve_cache(),
            gateway_index: Arc::new(ArcSwap::from_pointee(VirtualGatewayIndex::default())),
            backend_watcher: None,
            listener_role: ListenerRole::Combined,
        }
    }

    /// Create a new request handler with all features including plugin manager
    #[allow(clippy::too_many_arguments)]
    pub fn with_all_features(
        router: Arc<Router>,
        proxy: Arc<HttpProxy>,
        request_count: Arc<AtomicUsize>,
        middleware_chain: Arc<[Arc<dyn Middleware>]>,
        farp_handler: Option<Arc<FarpApiHandler>>,
        protocol_handlers: Arc<[Arc<dyn ProtocolHandler>]>,
        health_tracker: Option<Arc<HealthTracker>>,
        circuit_breaker: Option<Arc<CircuitBreaker>>,
        plugin_manager: Option<Arc<PluginManager>>,
        metrics_collector: Arc<MetricsCollector>,
        activity_log: Arc<ActivityLog>,
        config: Option<Arc<octopus_config::Config>>,
    ) -> Self {
        let farp_registry = farp_handler.as_ref().map(|h| Arc::clone(h.registry()));
        let farp_federation = farp_handler.as_ref().map(|h| Arc::clone(h.federation()));
        let farp_binding = farp_handler.as_ref().map(|h| h.binding_handle());
        let admin_handler = AdminHandler::with_all(
            Arc::clone(&router),
            Arc::clone(&request_count),
            health_tracker,
            circuit_breaker,
            plugin_manager,
            Some(Arc::clone(&metrics_collector)),
            Some(Arc::clone(&activity_log)),
            farp_registry,
            farp_federation,
            farp_binding,
            config,
        );

        Self {
            router,
            proxy,
            request_count,
            in_flight: Arc::default(),
            admin_handler,
            middleware_chain,
            farp_handler,
            protocol_handlers,
            metrics_collector,
            activity_log,
            ws_active_count: Arc::new(AtomicUsize::new(0)),
            sse_active_count: Arc::new(AtomicUsize::new(0)),
            auth_registry: None,
            admin_auth_provider: None,
            admin_allowed_ips: Vec::new(),
            lifecycle: None,
            probe_routes: ProbeRoutes::default(),
            enforce_sni_check: true,
            request_limits: None,
            stream_request_bodies: true,
            request_buffer_size: DEFAULT_REQUEST_BUFFER_SIZE,
            stream_response_bodies: true,
            resolve_cache: new_resolve_cache(),
            gateway_index: Arc::new(ArcSwap::from_pointee(VirtualGatewayIndex::default())),
            backend_watcher: None,
            listener_role: ListenerRole::Combined,
        }
    }

    /// Create a new request handler with middleware chain
    pub fn with_middleware(
        router: Arc<Router>,
        proxy: Arc<HttpProxy>,
        request_count: Arc<AtomicUsize>,
        middleware_chain: Arc<[Arc<dyn Middleware>]>,
    ) -> Self {
        let metrics_collector = Arc::new(MetricsCollector::new());
        let activity_log = Arc::new(ActivityLog::default());

        let admin_handler = AdminHandler::new(Arc::clone(&router), Arc::clone(&request_count));

        Self {
            router,
            proxy,
            request_count,
            in_flight: Arc::default(),
            admin_handler,
            middleware_chain,
            farp_handler: None,
            protocol_handlers: Arc::new([]),
            metrics_collector,
            activity_log,
            ws_active_count: Arc::new(AtomicUsize::new(0)),
            sse_active_count: Arc::new(AtomicUsize::new(0)),
            auth_registry: None,
            admin_auth_provider: None,
            admin_allowed_ips: Vec::new(),
            lifecycle: None,
            probe_routes: ProbeRoutes::default(),
            enforce_sni_check: true,
            request_limits: None,
            stream_request_bodies: true,
            request_buffer_size: DEFAULT_REQUEST_BUFFER_SIZE,
            stream_response_bodies: true,
            resolve_cache: new_resolve_cache(),
            gateway_index: Arc::new(ArcSwap::from_pointee(VirtualGatewayIndex::default())),
            backend_watcher: None,
            listener_role: ListenerRole::Combined,
        }
    }

    /// Set the auth registry and admin auth provider for admin endpoint protection
    pub fn set_admin_auth(
        &mut self,
        registry: Arc<octopus_auth::AuthProviderRegistry>,
        admin_provider: Option<String>,
    ) {
        self.auth_registry = Some(registry);
        self.admin_auth_provider = admin_provider;
    }

    /// Enforce the built-in admin session auth (`OCTOPUS_ADMIN_PASSWORD` and/or
    /// `OCTOPUS_ADMIN_API_TOKEN`) on the admin API and server-rendered pages.
    /// Lives in the admin handler, so a clone of this handler carries it.
    pub fn set_admin_session_auth(&mut self, auth: Arc<octopus_admin::auth::AdminAuth>) {
        self.admin_handler = self.admin_handler.clone().with_admin_auth(auth);
    }

    /// Set the admin IP allowlist (empty = all allowed). Entries are parsed as
    /// IP / CIDR / range patterns; invalid entries are skipped with a warning.
    /// Enforced independently of admin auth.
    pub fn set_admin_allowed_ips(&mut self, allowed_ips: &[String]) {
        self.admin_allowed_ips = allowed_ips
            .iter()
            .filter_map(|s| match octopus_middleware::IpPattern::parse(s) {
                Ok(p) => Some(p),
                Err(e) => {
                    tracing::warn!(pattern = %s, error = %e, "Ignoring invalid admin allowed_ips entry");
                    None
                }
            })
            .collect();
    }

    /// Enable Kubernetes-style health probe endpoints (`/livez`, `/readyz`,
    /// `/startupz`) backed by the given lifecycle state.
    pub fn set_lifecycle(&mut self, lifecycle: LifecycleState, probe_routes: ProbeRoutes) {
        self.lifecycle = Some(lifecycle);
        self.probe_routes = probe_routes;
    }

    /// Get the number of requests in flight. A request is in flight until its
    /// response body has been handed to the connection in full or dropped, so
    /// open event streams, downloads and gRPC calls count, and a WebSocket
    /// counts until it closes. Health probes and metrics scrapes never do.
    pub fn in_flight_requests(&self) -> usize {
        self.in_flight.load(Ordering::Relaxed)
    }

    /// Get the number of active WebSocket connections
    pub fn active_ws_connections(&self) -> usize {
        self.ws_active_count.load(Ordering::Relaxed)
    }

    /// Get the number of active SSE connections
    pub fn active_sse_connections(&self) -> usize {
        self.sse_active_count.load(Ordering::Relaxed)
    }

    /// Get the metrics collector
    pub fn metrics_collector(&self) -> Arc<MetricsCollector> {
        Arc::clone(&self.metrics_collector)
    }

    /// Get the activity log
    pub fn activity_log(&self) -> Arc<ActivityLog> {
        Arc::clone(&self.activity_log)
    }

    /// Extract the request host used for host-aware routing.
    ///
    /// Prefers the HTTP/2 `:authority` (exposed as the URI host), falling back
    /// to the `Host` header. Both go through
    /// [`octopus_router::host::normalize_request_host`]: the port and one
    /// trailing dot are dropped and the result is lowercased, while a bracketed
    /// IPv6 literal stays whole. Empty when no host is present. Host-agnostic
    /// routes match any value.
    fn request_host<B>(req: &Request<B>) -> String {
        if let Some(h) = req.uri().host() {
            return octopus_router::host::normalize_request_host(h);
        }
        req.headers()
            .get("host")
            .and_then(|v| v.to_str().ok())
            .map(octopus_router::host::normalize_request_host)
            .unwrap_or_default()
    }

    /// Whether the request host is consistent with the negotiated TLS SNI.
    /// An empty SNI (none negotiated, or plaintext) is treated as consistent.
    /// Used to reject `Host`/`:authority` values that disagree with the SNI a
    /// connection was established for (anti host-spoofing / HTTP/2 coalescing).
    fn host_matches_sni(host: &str, sni: &str) -> bool {
        sni.is_empty() || host == sni
    }

    /// Enable/disable the `Host == TLS SNI` anti-spoof check (default enabled).
    pub fn set_enforce_sni_check(&mut self, enforce: bool) {
        self.enforce_sni_check = enforce;
    }

    /// Configure request body streaming: whether bodies may be streamed at
    /// all, and the largest body of known length that is buffered instead
    /// (and so retried). See `gateway.stream_request_bodies` and
    /// `gateway.request_buffer_size`.
    pub fn set_body_streaming(&mut self, enabled: bool, buffer_size: usize) {
        self.stream_request_bodies = enabled;
        self.request_buffer_size = buffer_size;
    }

    /// Configure response body streaming: whether upstream response bodies
    /// are forwarded as they arrive when no middleware needs them. See
    /// `gateway.stream_response_bodies`.
    pub fn set_response_streaming(&mut self, enabled: bool) {
        self.stream_response_bodies = enabled;
    }

    /// Set the gateway-wide request limits (`None` disables enforcement).
    pub fn set_request_limits(&mut self, limits: Option<octopus_middleware::RequestLimits>) {
        self.request_limits = limits.map(Arc::new);
    }

    /// Install the backend watcher used to keep EndpointSlice-backed convention
    /// upstreams' pod instances live.
    pub fn set_backend_watcher(&mut self, watcher: Arc<dyn octopus_core::BackendWatcher>) {
        self.backend_watcher = Some(watcher);
    }

    /// Wire the shared virtual gateway index (from the k8s operator) so the handler
    /// can resolve a request's gateway by host for gateway-level behavior.
    pub fn set_gateway_index(&mut self, index: Arc<ArcSwap<VirtualGatewayIndex>>) {
        self.gateway_index = index;
    }

    /// Set which traffic this listener serves (default `Combined`).
    pub fn set_listener_role(&mut self, role: ListenerRole) {
        self.listener_role = role;
    }

    /// Which traffic this listener serves.
    pub fn listener_role(&self) -> ListenerRole {
        self.listener_role
    }

    /// Whether this listener answers the built-in admin, FARP and metrics paths.
    fn serves_internal(&self) -> bool {
        self.listener_role != ListenerRole::Public
    }

    /// Whether this listener proxies traffic through the router.
    fn serves_proxy(&self) -> bool {
        self.listener_role != ListenerRole::Private
    }

    /// The 404 the private listener answers for anything it does not serve.
    fn private_not_found() -> Response<Body> {
        let body = serde_json::json!({
            "error": "not_found",
            "message": PRIVATE_NOT_FOUND_MESSAGE,
        });
        Response::builder()
            .status(StatusCode::NOT_FOUND)
            .header(http::header::CONTENT_TYPE, "application/json")
            .body(buffered(serde_json::to_vec(&body).unwrap_or_default()))
            .unwrap()
    }

    /// Whether to reject this request because its `Host`/`:authority` disagrees
    /// with the negotiated TLS SNI. Always `false` when the check is disabled or
    /// no SNI was negotiated.
    fn should_reject_sni(&self, host: &str, sni: Option<&str>) -> bool {
        if !self.enforce_sni_check {
            return false;
        }
        match sni {
            Some(s) => !Self::host_matches_sni(host, s),
            None => false,
        }
    }

    /// Service-DNS key for a convention target: `<svc>.<ns>.svc` (matching the
    /// Gateway API translation's backend address form).
    fn convention_key(target: &ConventionTarget) -> String {
        format!("{}.{}.svc", target.service, target.namespace)
    }

    /// Build the Service-DNS upstream cluster for a convention target, registered
    /// under `key` (which may be gateway-scoped) but pointing at the real Service
    /// DNS address (`{svc}.{ns}.svc`).
    fn convention_upstream(key: &str, target: &ConventionTarget) -> UpstreamCluster {
        let dns = Self::convention_key(target);
        let mut cluster = UpstreamCluster::new(key.to_string());
        cluster.add_instance(UpstreamInstance::new(
            format!("{dns}:{}", target.port),
            dns,
            target.port,
        ));
        cluster
    }

    /// Idempotently register the Service-DNS upstream for a convention target
    /// under cluster name `key`, returning that key.
    fn register_convention_upstream(&self, key: &str, target: &ConventionTarget) -> String {
        let owned = target.clone();
        let key_owned = key.to_string();
        self.router
            .ensure_upstream(key, move || Self::convention_upstream(&key_owned, &owned));
        key.to_string()
    }

    /// Format a stable synthetic upstream key from an origin's host and port.
    fn origin_key(origin: &octopus_router::UpstreamOrigin) -> String {
        format!("__origin__:{}:{}", origin.host, origin.port)
    }

    /// Returns a stable synthetic upstream key for an external-origin route,
    /// or `None` when the route has no `proxy.origin`.
    #[cfg(test)]
    fn origin_upstream_key(route: &Route) -> Option<String> {
        route
            .proxy
            .as_ref()
            .and_then(|p| p.origin.as_ref())
            .map(Self::origin_key)
    }

    /// Idempotently register a single-instance upstream cluster for an external
    /// origin, returning the cluster key. Mirrors `register_convention_upstream`.
    fn register_origin_upstream(
        &self,
        key: &str,
        origin: &octopus_router::UpstreamOrigin,
    ) -> String {
        let host = origin.host.clone();
        let port = origin.port;
        let tls = matches!(origin.scheme, octopus_router::Scheme::Https);
        let sni = origin.sni.clone();
        let verify = origin.tls_verify;
        let key_owned = key.to_string();
        self.router.ensure_upstream(key, move || {
            let mut cluster = UpstreamCluster::new(&key_owned);
            let mut instance = UpstreamInstance::new(&key_owned, host.clone(), port);
            instance.set_tls(tls, sni, verify);
            cluster.add_instance(instance);
            cluster
        });
        key.to_string()
    }

    /// Resolve the upstream cluster name and any path rewrite for a matched route.
    ///
    /// For convention routes the `{namespace, service}` target is derived from the
    /// host (cached), then the path-split
    /// [`route_rules`](octopus_router::Convention::route_rules) select a rule that
    /// may override the derived service/port (e.g. `/api/*` → the tenant API) and
    /// yield a [`PathRewrite`] the caller applies before proxying. Non-convention
    /// routes pass through their declared upstream with no rewrite.
    async fn resolve_upstream_with_path(
        &self,
        route: &Route,
        host: &str,
        path: &str,
    ) -> Result<(String, Option<PathRewrite>)> {
        // External-origin routes bypass cluster resolution entirely: build a
        // synthetic single-instance cluster keyed by host:port and return it.
        if let Some(origin) = route.proxy.as_ref().and_then(|p| p.origin.as_ref()) {
            let key = Self::origin_key(origin);
            self.register_origin_upstream(&key, origin);
            return Ok((key, None));
        }

        let Some(conv) = &route.convention else {
            return Ok((route.upstream_name.clone(), None));
        };

        // Cache the (expensive) host derivation; the cheap path-rule application
        // and registration/keep-alive run per request so cached hits stay live.
        let base = match self.resolve_cache.get(host) {
            Some(t) => t,
            None => {
                let t = self.derive_target(conv, host).await?;
                self.resolve_cache.insert(host.to_string(), t.clone());
                t
            }
        };

        let (target, rewrite) = conv.apply_route_rules(base, path);

        // Per-gateway upstream isolation (W4): scope the derived upstream key by
        // the route's gateway so two gateways resolving the same Service get
        // independent load-balancer / circuit-breaker state.
        let key =
            gateway_scoped_upstream(route.gateway_id.as_deref(), &Self::convention_key(&target));

        // EndpointSlice backend: delegate to the watcher, which keeps the
        // cluster's pod instances live. Falls back to Service DNS when no
        // watcher is installed (e.g. running without the Kubernetes operator).
        if matches!(conv.backend, BackendStrategy::EndpointSlice) {
            if let Some(watcher) = &self.backend_watcher {
                watcher.ensure(&target.namespace, &target.service, target.port, &key);
                return Ok((key, rewrite));
            }
        }
        Ok((self.register_convention_upstream(&key, &target), rewrite))
    }

    /// Rate-limit bucket key for a route, namespaced by its virtual gateway so two
    /// gateways with the same path get independent buckets (per-gateway isolation).
    /// Ungated routes (`gateway_id == None`) keep the bare path for compatibility.
    fn gateway_scoped_rate_limit_key(gateway_id: Option<&str>, path: &str) -> String {
        match gateway_id {
            Some(gateway) => format!("{gateway}:{path}"),
            None => path.to_string(),
        }
    }

    /// Apply a convention path-split [`PathRewrite`] to `path` (strip then add).
    fn apply_convention_rewrite(path: String, rewrite: &Option<PathRewrite>) -> String {
        let Some(rw) = rewrite else { return path };
        let mut out = path;
        if let Some(strip) = &rw.strip {
            if let Some(stripped) = out.strip_prefix(strip.as_str()) {
                out = stripped.to_string();
            }
        }
        if let Some(add) = &rw.add {
            out = join_prefix(add, &out);
        }
        out
    }

    /// Build the upstream request path for `route`. In `PathMode::Passthrough`
    /// the original path is forwarded verbatim; otherwise the existing
    /// strip/add/convention rewrite is applied.
    fn compute_upstream_path(
        route: &Route,
        path: &str,
        conv_rewrite: &Option<PathRewrite>,
    ) -> String {
        if matches!(
            route.proxy.as_ref().map(|p| p.path_mode),
            Some(octopus_router::PathMode::Passthrough)
        ) {
            return path.to_string();
        }
        let mut upstream_path = path.to_string();
        if let Some(ref prefix) = route.strip_prefix {
            if let Some(stripped) = upstream_path.strip_prefix(prefix.as_str()) {
                upstream_path = stripped.to_string();
            }
        }
        if let Some(ref prefix) = route.add_prefix {
            upstream_path = join_prefix(prefix, &upstream_path);
        }
        Self::apply_convention_rewrite(upstream_path, conv_rewrite)
    }

    /// Test helper: resolve only the upstream key (path-less), kept so existing
    /// convention tests read clearly. Production code uses
    /// [`resolve_upstream_with_path`](Self::resolve_upstream_with_path).
    #[cfg(test)]
    async fn resolve_upstream(&self, route: &Route, host: &str) -> Result<String> {
        let (key, _rewrite) = self.resolve_upstream_with_path(route, host, "/").await?;
        Ok(key)
    }

    /// Derive the convention target for a host: optional Rhai script first
    /// (which may decline by returning `()`), then the label `layout`.
    async fn derive_target(&self, conv: &Convention, host: &str) -> Result<ConventionTarget> {
        if let Some(script) = &conv.script {
            match host_script_engine().resolve_host(script, host).await {
                Ok(Some(res)) => {
                    return Ok(ConventionTarget {
                        namespace: res.namespace,
                        service: res.service,
                        port: res.port.unwrap_or(conv.port),
                    });
                }
                Ok(None) => {} // script declined → fall back to label parsing
                Err(e) => {
                    warn!(host = %host, error = %e, "host-resolution script failed; falling back to convention layout");
                }
            }
        }
        conv.resolve(host).ok_or_else(|| {
            Error::RouteNotFound(format!("host '{host}' does not match the route convention"))
        })
    }

    /// Handle an incoming HTTP request (from Hyper with Incoming body)
    pub async fn handle<B>(&self, req: Request<B>) -> Result<Response<Body>>
    where
        B: http_body::Body<Data = Bytes> + Send + 'static,
        B::Error: std::fmt::Display,
    {
        // Health probes are answered before request accounting so a readiness
        // poll during drain never inflates the in-flight counter or holds up
        // graceful shutdown.
        if let Some(ref lifecycle) = self.lifecycle {
            if let Some(resp) =
                probes::handle_probe(lifecycle, &self.probe_routes, req.uri().path())
            {
                return Ok(resp.map(Either::Left));
            }
        }

        // Prometheus metrics, served wherever the internal endpoints live (the
        // gateway listener, or the admin listener once `admin.listen` is set)
        // so a ServiceMonitor / scrape annotation can reach it. Handled before
        // request accounting so scrapes don't skew gateway request metrics.
        if self.serves_internal() {
            let req_path = req.uri().path();
            if req_path == "/metrics" || req_path == "/__metrics" {
                let method = req.method().clone();
                let headers = req.headers().clone();
                let req_path = req_path.to_string();
                return self
                    .admin_handler
                    .handle(&method, &req_path, headers, Bytes::new())
                    .await
                    .map(|r| r.map(Either::Left));
            }
        }

        self.request_count.fetch_add(1, Ordering::Relaxed);

        // In flight until the client has the whole response, so the body
        // takes the count with it; an error gives it up here.
        let in_flight = CountGuard::new(&self.in_flight);
        let response = self.handle_counted(req).await?;
        Ok(response.map(|body| {
            let mut body = match body {
                Either::Left(full) => StreamedBody::new(BodySource::Buffered(full)),
                Either::Right(streamed) => streamed,
            };
            body.in_flight = Some(in_flight);
            Either::Right(body)
        }))
    }

    /// [`handle`](Self::handle) for a request that is in the request counts:
    /// anything but a probe or a metrics scrape.
    async fn handle_counted<B>(&self, req: Request<B>) -> Result<Response<Body>>
    where
        B: http_body::Body<Data = Bytes> + Send + 'static,
        B::Error: std::fmt::Display,
    {
        let method = req.method().clone();
        let path = req.uri().path().to_string();

        debug!(
            method = %method,
            path = %path,
            "Handling request"
        );

        // Handle internal API routes (built-in, not proxied)
        // Internal routes use __ prefix by default
        if self.serves_internal() && (path.starts_with("/__admin") || path.starts_with("/admin")) {
            // Enforce the admin IP allowlist (empty = all allowed) before auth.
            if !self.admin_allowed_ips.is_empty() {
                let client_ip = req.extensions().get::<ClientAddr>().map(|c| c.0.ip());
                if !admin_ip_allowed(&self.admin_allowed_ips, client_ip) {
                    tracing::warn!(client = ?client_ip, "Admin request rejected by allowed_ips");
                    return Ok(Response::builder()
                        .status(StatusCode::FORBIDDEN)
                        .body(buffered("Forbidden"))
                        .unwrap());
                }
            }

            // Check admin auth if configured
            if let (Some(ref registry), Some(ref provider_name)) =
                (&self.auth_registry, &self.admin_auth_provider)
            {
                // Skip auth for static assets (CSS, JS, fonts)
                let is_asset = path.contains("/static/") || path.contains("/_next/");
                if !is_asset {
                    let tls_cn = req
                        .extensions()
                        .get::<octopus_tls::TlsClientCn>()
                        .and_then(|cn| cn.0.clone());
                    let auth_req = octopus_auth::AuthRequest {
                        headers: req.headers(),
                        method: req.method(),
                        uri: req.uri(),
                        tls_client_cn: tls_cn.as_deref(),
                    };
                    match registry.authenticate(provider_name, &auth_req).await {
                        Ok(octopus_auth::AuthResult::Authenticated(_)) => {
                            // Proceed
                        }
                        Ok(octopus_auth::AuthResult::Unauthenticated)
                        | Ok(octopus_auth::AuthResult::Failed(_)) => {
                            let body = serde_json::json!({
                                "error": "unauthorized",
                                "message": "Admin authentication required"
                            });
                            return Ok(Response::builder()
                                .status(StatusCode::UNAUTHORIZED)
                                .header("Content-Type", "application/json")
                                .header("WWW-Authenticate", "Bearer")
                                .body(buffered(serde_json::to_vec(&body).unwrap_or_default()))
                                .unwrap());
                        }
                        Err(_) => {
                            return Ok(Response::builder()
                                .status(StatusCode::INTERNAL_SERVER_ERROR)
                                .body(buffered("Auth error"))
                                .unwrap());
                        }
                    }
                }
            }

            let admin_path = if path.starts_with("/__admin") {
                path.replacen("/__admin", "/admin", 1)
            } else {
                path.clone()
            };
            // Forward the original headers, path query and request body so admin
            // write endpoints (JSON CRUD) can read their body. The admin branch
            // always returns, so consuming `req` here is safe.
            let admin_headers = req.headers().clone();
            let admin_target = match req.uri().query() {
                Some(q) => format!("{admin_path}?{q}"),
                None => admin_path,
            };
            // Read within the gateway's request limits, like any other body.
            let (parts, body) = req.into_parts();
            let admin_body = match self.read_body_within_limits(&parts, body).await {
                Ok(Ok(bytes)) => bytes,
                Ok(Err(rejection)) => return Ok(rejection),
                Err(e) => {
                    return Ok(Response::builder()
                        .status(StatusCode::BAD_REQUEST)
                        .body(buffered(format!("Failed to read admin request body: {e}")))
                        .unwrap());
                }
            };
            return self
                .admin_handler
                .handle(&method, &admin_target, admin_headers, admin_body)
                .await
                .map(|r| r.map(Either::Left));
        }

        // WebSocket, SSE and gRPC requests are exchanged with the upstream in
        // their own way, but only at the end of this function: until then they
        // take the same path as any other proxied request. The private admin
        // listener never serves proxied traffic.
        let kind = if self.serves_proxy() {
            ExchangeKind::of(&req)
        } else {
            ExchangeKind::Http
        };
        let mut req = req;
        let upgrade: UpgradeSlot = Arc::new(std::sync::Mutex::new(
            (kind == ExchangeKind::WebSocket).then(|| hyper::upgrade::on(&mut req)),
        ));

        // Enforce the header-derived limits (URI, headers, Content-Length)
        // before reading any of the body, so an oversize declared body is
        // answered 413 without forwarding or buffering a byte of it.
        let (parts, body) = req.into_parts();
        // The route's own body limit, when it sets one, replaces the gateway's
        // in every check below and while the body streams.
        let body_max = self.body_size_limit(&parts, &path);
        let stream = match kind {
            ExchangeKind::Http => self.should_stream_body(&parts, &body, &path),
            // A handshake has no body.
            ExchangeKind::WebSocket => false,
            // Small in practice; it is the response that streams.
            ExchangeKind::Sse => false,
            // A client-streaming or bidirectional call may not end, so its
            // body is read into memory only for a middleware that needs it.
            ExchangeKind::Grpc => !self.chain_needs_request_body(&parts),
        };
        // A gRPC stream is limited per message, not in total.
        let head_max = if stream && kind == ExchangeKind::Grpc {
            Some(usize::MAX)
        } else {
            body_max
        };
        if let Some(rejection) = self.check_request_head(&parts, &body, head_max) {
            return Ok(rejection);
        }

        // Stream the body to the upstream, or read it into memory. A streamed
        // request runs through the middleware chain with an empty placeholder
        // body; `dispatch` forwards the real one, once.
        let mut req = Request::from_parts(parts, Full::new(Bytes::new()));
        let streamed = if stream {
            let limit = body_max.map(|max| max as u64);
            debug!(
                path = %path,
                size_hint = ?http_body::Body::size_hint(&body).exact(),
                max_body_size = ?limit,
                "Streaming request body to the upstream"
            );
            let body = octopus_proxy::body::box_body(body);
            // `max_body_size` (or the route's own) bounds each gRPC message
            // rather than the stream's total, as gRPC servers do, so a long
            // stream is not cut off; grpc-web-text is base64 and can't be
            // framed in flight, so it is limited in total instead.
            let per_message = kind == ExchangeKind::Grpc
                && !req
                    .headers()
                    .get(http::header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|v| v.starts_with("application/grpc-web-text"));
            Some(if per_message {
                StreamingBody::grpc(body, limit)
            } else {
                StreamingBody::new(body, limit)
            })
        } else if kind == ExchangeKind::WebSocket {
            req.extensions_mut().insert(WebSocketRequest);
            None
        } else {
            match self.buffer_body(body, body_max).await? {
                Ok(bytes) => *req.body_mut() = Full::new(bytes),
                Err(too_large) => return Ok(too_large),
            }
            None
        };

        // FARP registration and the docs it serves are internal endpoints.
        if self.serves_internal() && kind == ExchangeKind::Http {
            // Handle FARP v1 push protocol routes (/_farp/v1/*)
            // Per FARP spec: /_farp/v1/register, /_farp/v1/heartbeat/{id}, etc.
            if path.starts_with("/_farp/v1") {
                if let Some(farp_handler) = &self.farp_handler {
                    debug!("Routing to FARP handler (v1 push protocol)");
                    let internal_path = path.replacen("/_farp/v1", "/farp", 1);
                    let (parts, body) = req.into_parts();
                    let mut builder = http::Request::builder()
                        .method(parts.method)
                        .version(parts.version);

                    for (key, value) in parts.headers.iter() {
                        builder = builder.header(key, value);
                    }

                    let internal_req = builder.uri(internal_path).body(body).map_err(|e| {
                        Error::InvalidRequest(format!("Failed to build request: {e}"))
                    })?;

                    return farp_handler
                        .handle(internal_req)
                        .await
                        .map(|r| r.map(Either::Left));
                }
            }

            // Handle internal FARP API routes (with __ prefix)
            // Support both /__farp and /__/farp patterns
            if path.starts_with("/__/farp") || path.starts_with("/__farp") {
                if let Some(farp_handler) = &self.farp_handler {
                    debug!("Routing to FARP handler (internal)");
                    // Remove __ prefix before passing to FARP handler
                    let internal_path = if path.starts_with("/__/farp") {
                        path.replacen("/__/farp", "/farp", 1)
                    } else {
                        path.replacen("/__farp", "/farp", 1)
                    };
                    let (parts, body) = req.into_parts();
                    let mut builder = http::Request::builder()
                        .method(parts.method)
                        .version(parts.version);

                    // Copy headers
                    for (key, value) in parts.headers.iter() {
                        builder = builder.header(key, value);
                    }

                    let internal_req = builder.uri(internal_path).body(body).map_err(|e| {
                        Error::InvalidRequest(format!("Failed to build request: {e}"))
                    })?;

                    return farp_handler
                        .handle(internal_req)
                        .await
                        .map(|r| r.map(Either::Left));
                }
            }

            // Also support legacy /farp paths for backwards compatibility
            if path.starts_with("/farp") {
                if let Some(farp_handler) = &self.farp_handler {
                    debug!("Routing to FARP handler");
                    return farp_handler.handle(req).await.map(|r| r.map(Either::Left));
                }
            }

            // Root-level documentation routes (/swagger, /docs, /redoc)
            if path == "/swagger" || path == "/docs" || path == "/redoc" {
                if let Some(farp_handler) = &self.farp_handler {
                    debug!("Routing to FARP docs handler");
                    let internal_path = if path == "/redoc" {
                        "/farp/redoc".to_string()
                    } else {
                        "/farp/docs".to_string()
                    };
                    let (parts, body) = req.into_parts();
                    let mut builder = http::Request::builder()
                        .method(parts.method)
                        .version(parts.version);

                    for (key, value) in parts.headers.iter() {
                        builder = builder.header(key, value);
                    }

                    let internal_req = builder.uri(internal_path).body(body).map_err(|e| {
                        Error::InvalidRequest(format!("Failed to build request: {e}"))
                    })?;

                    return farp_handler
                        .handle(internal_req)
                        .await
                        .map(|r| r.map(Either::Left));
                }
            }
        }

        // The private admin listener stops here: everything below is routing.
        if !self.serves_proxy() {
            return Ok(Self::private_not_found());
        }

        // Check protocol handlers. The kinds this handler exchanges itself are
        // not theirs to answer.
        for handler in self.protocol_handlers.iter() {
            if kind == ExchangeKind::Http && handler.can_handle(&req) {
                debug!(
                    protocol = %handler.protocol_type(),
                    "Routing to protocol handler"
                );
                return handler.handle(req).await.map(|r| r.map(Either::Left));
            }
        }

        let host = Self::request_host(&req);

        // Anti host-spoofing: reject when the Host/:authority disagrees with the
        // TLS SNI the connection was established for (also the correct response
        // for HTTP/2 connection-coalescing across tenants). Gated by config.
        let sni = req
            .extensions()
            .get::<octopus_tls::TlsSniName>()
            .and_then(|s| s.0.as_deref());
        if self.should_reject_sni(&host, sni) {
            warn!(host = %host, sni = ?sni, "Host does not match TLS SNI; returning 421");
            let resp = Response::builder()
                .status(StatusCode::MISDIRECTED_REQUEST)
                .body(buffered(Bytes::from_static(
                    b"Misdirected Request: Host does not match TLS SNI",
                )))
                .map_err(|e| Error::Config(e.to_string()))?;
            return Ok(resp);
        }

        // Pre-match route to inject auth context into extensions for auth middleware
        if let Ok(route) = self
            .router
            .find_route(&host, req.method(), req.uri().path())
        {
            req.extensions_mut()
                .insert(octopus_middleware::MatchedRouteAuth {
                    auth_provider: route.auth_provider.clone(),
                    skip_auth: route.skip_auth,
                    require_roles: route.require_roles.clone(),
                    require_scopes: route.require_scopes.clone(),
                    authz_rule: route.authz_rule.clone(),
                    upstream: route.upstream_name.clone(),
                    metadata: route.metadata.clone(),
                });

            // Expose the matched route's virtual gateway for gateway-aware
            // middleware/plugins (per-request gateway context).
            req.extensions_mut()
                .insert(octopus_middleware::ResolvedGateway {
                    gateway_id: route.gateway_id.as_deref().map(str::to_string),
                });

            // Inject per-route CORS override if configured
            if let Some(ref cors_override) = route.cors {
                req.extensions_mut()
                    .insert(matched_route_cors(cors_override));
            }

            // Inject the per-route rate limit (keyed by the route's path pattern)
            // so the route-aware rate limiter can enforce it.
            if let Some((requests_per_window, window_size)) = route.rate_limit {
                req.extensions_mut()
                    .insert(octopus_middleware::MatchedRouteRateLimit {
                        key: Self::gateway_scoped_rate_limit_key(
                            route.gateway_id.as_deref(),
                            &route.path,
                        ),
                        requests_per_window,
                        window_size,
                    });
            }
        } else if let Some(gw) = self.gateway_index.load().resolve(&host) {
            // No specific route matched, but the host belongs to a virtual gateway:
            // expose it and apply its CORS so the CORS middleware can answer a
            // preflight (`OPTIONS`) for the gateway's domain.
            req.extensions_mut()
                .insert(octopus_middleware::ResolvedGateway {
                    gateway_id: Some(gw.id.to_string()),
                });
            if let Some(cors) = &gw.policy.cors {
                req.extensions_mut().insert(matched_route_cors(cors));
            }
        }

        // Execute middleware chain if configured
        if !self.middleware_chain.is_empty() {
            debug!(
                middleware_count = self.middleware_chain.len(),
                "Executing middleware chain"
            );

            // Create final handler closure
            // Middleware chain operates on Full<Bytes> bodies (octopus_core::middleware::Body).
            // A streamed body bypasses the chain: the closure hands it to the
            // proxy the first time the chain reaches the end. A middleware that
            // calls `next` again gets an error rather than an empty body.
            // A streamed response body bypasses the chain the same way: the
            // closure parks it in `response_slot` and sends an empty placeholder
            // back through the middleware, tagged so it can be matched up again.
            let handler = self.clone();
            let was_streamed = streamed.is_some();
            let slot = Arc::new(std::sync::Mutex::new(streamed));
            let response_slot: ResponseSlot = Arc::default();
            let parked = Arc::clone(&response_slot);
            let attempts = Arc::new(std::sync::atomic::AtomicU64::new(0));
            let final_handler = Box::new(move |req: Request<octopus_core::middleware::Body>| {
                let handler = handler.clone();
                let parked = Arc::clone(&parked);
                let upgrade = Arc::clone(&upgrade);
                let attempt = attempts.fetch_add(1, Ordering::Relaxed);
                let body = slot
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take();
                Box::pin(async move {
                    if was_streamed && body.is_none() {
                        return Err(Error::Internal(
                            "the request body was streamed to the upstream once and cannot \
                             be replayed; a middleware that calls next more than once must \
                             return true from needs_request_body"
                                .to_string(),
                        ));
                    }
                    let response = handler.dispatch(kind, req, body, &upgrade).await?;
                    Ok(park_streamed_body(response, &parked, attempt))
                })
                    as std::pin::Pin<
                        Box<
                            dyn std::future::Future<
                                    Output = Result<Response<octopus_core::middleware::Body>>,
                                > + Send,
                        >,
                    >
            });

            // Execute middleware chain with final handler
            let next = octopus_core::middleware::Next::with_handler(
                Arc::clone(&self.middleware_chain),
                final_handler,
            );
            let response = next.run(req).await?;
            return Ok(reattach_streamed_body(response, &response_slot));
        }

        // No middleware, handle directly
        self.dispatch(kind, req, streamed, &upgrade).await
    }

    /// Exchange a request that passed the checks with its upstream.
    /// `streamed` is the client's body when it is not in `req`.
    async fn dispatch(
        &self,
        kind: ExchangeKind,
        req: Request<Full<Bytes>>,
        streamed: Option<StreamingBody>,
        upgrade: &UpgradeSlot,
    ) -> Result<Response<Body>> {
        match kind {
            ExchangeKind::Http => self.handle_proxy_request(req, streamed).await,
            ExchangeKind::WebSocket => self.handle_websocket_upgrade(req, upgrade).await,
            ExchangeKind::Sse => self.handle_sse_proxy(req).await,
            ExchangeKind::Grpc => self.handle_grpc_proxy(req, streamed).await,
        }
    }

    /// Whether any middleware in the chain needs the body of this request.
    fn chain_needs_request_body(&self, parts: &http::request::Parts) -> bool {
        self.middleware_chain
            .iter()
            .any(|mw| mw.needs_request_body(parts))
    }

    /// Decide whether a request's body is streamed to the upstream rather than
    /// read into memory.
    ///
    /// A body is buffered when it is empty, when its length is known and at
    /// most `request_buffer_size` (so it can be retried) and it declares no
    /// trailers, when streaming is off, when the request goes to an internal
    /// endpoint (FARP) or a protocol handler, when its route sets
    /// `buffer_request_body`, or when any middleware in the chain needs the
    /// body. Everything else streams, trailers included.
    fn should_stream_body<B>(&self, parts: &http::request::Parts, body: &B, path: &str) -> bool
    where
        B: http_body::Body,
    {
        if !self.stream_request_bodies || !self.serves_proxy() || body.is_end_stream() {
            return false;
        }
        // A body declaring trailers (`Trailer`) streams whatever its size: a
        // buffered body cannot carry trailers, so buffering would drop them.
        let declares_trailers = parts.headers.contains_key(http::header::TRAILER);
        if let Some(len) = body.size_hint().exact() {
            if len == 0 || (len <= self.request_buffer_size as u64 && !declares_trailers) {
                return false;
            }
        }
        if self.serves_internal() && self.farp_handler.is_some() && is_farp_path(path) {
            return false;
        }

        let probe = Request::from_parts(parts.clone(), Full::<Bytes>::default());
        if self.protocol_handlers.iter().any(|h| h.can_handle(&probe)) {
            return false;
        }
        let host = Self::request_host(&probe);
        if self
            .router
            .find_route(&host, &parts.method, path)
            .is_ok_and(|route| route.buffer_request_body)
        {
            return false;
        }
        !self.chain_needs_request_body(parts)
    }

    /// The body-size cap for a request: its route's `max_body_size` when the
    /// route sets one, else the gateway's. `None` when request limits are
    /// off, in which case no route cap applies either.
    fn body_size_limit(&self, parts: &http::request::Parts, path: &str) -> Option<usize> {
        let limits = self.request_limits.as_deref()?;
        let probe = Request::from_parts(parts.clone(), ());
        let host = Self::request_host(&probe);
        let route_max = self
            .router
            .find_route(&host, &parts.method, path)
            .ok()
            .and_then(|route| route.max_body_size);
        Some(route_max.unwrap_or_else(|| limits.max_body_size()))
    }

    /// Check a request's head against the request limits before any of its
    /// body is read: URI length, header size, a declared `Content-Length`
    /// against `max` (see [`body_size_limit`](Self::body_size_limit)), and a
    /// body length the transport knows without one. Returns the rejection
    /// (`414`, `431` or `413`), or `None` when the request may proceed.
    fn check_request_head<B>(
        &self,
        parts: &http::request::Parts,
        body: &B,
        max: Option<usize>,
    ) -> Option<Response<Body>>
    where
        B: http_body::Body,
    {
        let (Some(limits), Some(max)) = (self.request_limits.as_deref(), max) else {
            return None;
        };
        if let Err(violation) = limits.check_parts_with_max_body(&parts.uri, &parts.headers, max) {
            warn!(%violation, "Rejecting request that exceeds gateway limits");
            return Some(limits.violation_response(&violation).map(Either::Left));
        }
        if let Some(len) = body.size_hint().exact() {
            if len > max as u64 {
                let violation = octopus_middleware::LimitViolation::BodyTooLarge {
                    len: usize::try_from(len).unwrap_or(usize::MAX),
                    max,
                };
                warn!(%violation, "Rejecting oversize request body");
                return Some(limits.violation_response(&violation).map(Either::Left));
            }
        }
        None
    }

    /// Read a whole request body into memory within the request limits: the
    /// head is checked first ([`check_request_head`](Self::check_request_head)),
    /// then the body is read up to its limit ([`buffer_body`](Self::buffer_body)).
    /// For the admin API, which needs the body in hand and so cannot stream it.
    /// A rejection comes back as `Err`.
    async fn read_body_within_limits<B>(
        &self,
        parts: &http::request::Parts,
        body: B,
    ) -> Result<std::result::Result<Bytes, Response<Body>>>
    where
        B: http_body::Body<Data = Bytes>,
        B::Error: std::fmt::Display,
    {
        let max = self.body_size_limit(parts, parts.uri.path());
        if let Some(rejection) = self.check_request_head(parts, &body, max) {
            return Ok(Err(rejection));
        }
        self.buffer_body(body, max).await
    }

    /// Read a request body into memory, enforcing `max` (see
    /// [`body_size_limit`](Self::body_size_limit)) frame by frame. An oversize
    /// body yields the `413` response (as `Err`), and is not read past the
    /// limit.
    async fn buffer_body<B>(
        &self,
        body: B,
        max: Option<usize>,
    ) -> Result<std::result::Result<Bytes, Response<Body>>>
    where
        B: http_body::Body<Data = Bytes>,
        B::Error: std::fmt::Display,
    {
        let (Some(limits), Some(max)) = (self.request_limits.as_deref(), max) else {
            return Ok(Ok(body
                .collect()
                .await
                .map_err(|e| Error::InvalidRequest(format!("Failed to read request body: {e}")))?
                .to_bytes()));
        };

        // Content-Length is absent on chunked, HTTP/2 and HTTP/3 requests,
        // so the header check cannot bound the body on its own. Accumulate
        // frame by frame and stop the moment the cap is passed, so an
        // oversize body is never fully held and its stream is not drained.
        let mut buf = bytes::BytesMut::new();
        let mut body = std::pin::pin!(body);

        while let Some(frame) = body.frame().await {
            let frame = frame
                .map_err(|e| Error::InvalidRequest(format!("Failed to read request body: {e}")))?;

            if let Some(data) = frame.data_ref() {
                let total = buf.len().saturating_add(data.len());
                if total > max {
                    let violation =
                        octopus_middleware::LimitViolation::BodyTooLarge { len: total, max };
                    warn!(%violation, "Rejecting oversize request body");
                    return Ok(Err(limits.violation_response(&violation).map(Either::Left)));
                }
            }

            if let Ok(data) = frame.into_data() {
                buf.extend_from_slice(&data);
            }
        }

        Ok(Ok(buf.freeze()))
    }

    /// Handle WebSocket upgrade requests.
    ///
    /// Called at the end of the middleware chain, like any proxied request;
    /// `upgrade` holds the client's connection, taken before the chain ran.
    ///
    /// Flow:
    /// 1. Route match → select upstream instance
    /// 2. Build forwarded headers (X-Forwarded-For, Origin, Cookie, etc.)
    /// 3. **Connect to upstream WS first** (with timeout) — fail fast with 502 if unreachable
    /// 4. Only on success → build 101 response, take the client's upgrade
    /// 5. Spawn background proxy task with already-connected upstream
    /// 6. Return 101 to client
    async fn handle_websocket_upgrade(
        &self,
        req: Request<Full<Bytes>>,
        upgrade: &UpgradeSlot,
    ) -> Result<Response<Body>> {
        let method = req.method().clone();
        let path = req.uri().path().to_string();
        let host = Self::request_host(&req);

        tracing::info!(path = %path, "WebSocket upgrade request");

        // 1. Route match
        let route = self.router.find_route(&host, &method, &path).map_err(|e| {
            tracing::warn!(path = %path, error = %e, "No route for WebSocket");
            Error::RouteNotFound(format!("No route for WebSocket path: {path}"))
        })?;

        // Select upstream instance (convention routes derive it from the host)
        let (upstream_key, conv_rewrite) = self
            .resolve_upstream_with_path(&route, &host, &path)
            .await?;
        let instance = self.select_stream_instance(&upstream_key).map_err(|e| {
            tracing::error!(upstream = %upstream_key, error = %e, "No upstream for WebSocket");
            Error::NoHealthyUpstream
        })?;
        let connection = InstanceConnection::open_stream(&instance, &self.ws_active_count);

        // Build upstream WebSocket URL with path rewriting
        let upstream_base = instance.base_url();
        let upstream_path = Self::compute_upstream_path(&route, &path, &conv_rewrite);
        let upstream_ws_url = upstream_base
            .replace("http://", "ws://")
            .replace("https://", "wss://");
        // Logged without the query string, which can carry a token.
        let upstream_url = format!("{upstream_ws_url}{upstream_path}");
        let connect_url = match req.uri().query() {
            // A prefix strip can leave no path; the query needs one before it.
            Some(query) if upstream_path.is_empty() => format!("{upstream_url}/?{query}"),
            Some(query) => format!("{upstream_url}?{query}"),
            None => upstream_url.clone(),
        };

        // 2. Build forwarded headers from client request
        let forwarded_headers = octopus_protocols::build_forwarded_headers(&req);

        // 3. Connect to upstream FIRST — fail fast with 502 if unreachable
        let config = octopus_protocols::WebSocketConfig::default();
        let upstream_stream = octopus_protocols::connect_upstream(
            &connect_url,
            &forwarded_headers,
            &config,
        )
        .await
        .map_err(|e| {
            tracing::error!(upstream = %upstream_url, error = %e, "Upstream WebSocket connect failed");
            Error::UpstreamConnection(e)
        })?;

        // 4. Upstream connected — now build 101 response (validates handshake)
        let response =
            octopus_protocols::build_upgrade_response(&req).map_err(Error::InvalidRequest)?;

        let on_upgrade = upgrade
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .ok_or_else(|| {
                Error::Internal("the client's connection was already upgraded".to_string())
            })?;

        // The socket outlives this request, so it is in flight by itself.
        let in_flight = CountGuard::new(&self.in_flight);
        let metrics = self.metrics_collector.clone();
        let route_key = format!("WS {path}");

        // 5. Spawn proxy task with already-connected upstream
        let ws_config = config.to_tungstenite_config();
        tokio::spawn(async move {
            // Counted until this task ends, however it ends.
            let _counted = (connection, in_flight);
            match on_upgrade.await {
                Ok(upgraded) => {
                    tracing::debug!(upstream = %upstream_url, "WebSocket upgrade complete");

                    // Wrap upgraded client connection with size limits
                    let io = hyper_util::rt::TokioIo::new(upgraded);
                    let client_ws = tokio_tungstenite::WebSocketStream::from_raw_socket(
                        io,
                        tokio_tungstenite::tungstenite::protocol::Role::Server,
                        Some(ws_config),
                    )
                    .await;

                    // Run bidirectional proxy
                    match octopus_protocols::proxy_websocket_connected(
                        client_ws,
                        upstream_stream,
                        &config,
                    )
                    .await
                    {
                        Ok(stats) => {
                            tracing::info!(
                                c2u = stats.client_to_upstream,
                                u2c = stats.upstream_to_client,
                                bytes = stats.bytes_transferred,
                                ms = stats.duration.as_millis() as u64,
                                "WebSocket proxy completed"
                            );
                            metrics.record_request(
                                &route_key,
                                stats.duration,
                                RequestOutcome::Success,
                            );
                        }
                        Err(e) => {
                            tracing::warn!(error = %e, "WebSocket proxy error");
                            metrics.record_request(
                                &route_key,
                                std::time::Duration::ZERO,
                                RequestOutcome::Error,
                            );
                        }
                    }
                }
                Err(e) => {
                    tracing::error!(error = %e, "WebSocket upgrade failed");
                }
            }
        });

        // 6. Return 101 Switching Protocols
        Ok(response.map(|_| buffered(Bytes::new())))
    }

    /// Handle SSE (Server-Sent Events) streaming proxy.
    ///
    /// Called at the end of the middleware chain, with the request body in
    /// memory (supports POST SSE). An event stream comes back with its
    /// `Incoming` body streamed directly to the client, never buffered. The
    /// client's `Accept` header brought the request here, so any other
    /// response is treated as on an ordinary request: buffered if a
    /// middleware needs its body.
    ///
    /// Features:
    /// - Preserves request body (POST SSE support)
    /// - Preserves query string
    /// - Forwards: Accept, Last-Event-ID, Authorization, Cookie, Content-Type,
    ///   Content-Length, X-Forwarded-For/Proto/Host, X-Real-IP, Host
    /// - Forwards Retry header from upstream response
    /// - Counted in `sse_active_count` and on the upstream instance until the
    ///   response body ends or is dropped ([`InstanceConnection`])
    /// - A connection of its own to the upstream, over TLS for an https one
    /// - Upstream connect timeout (10s)
    async fn handle_sse_proxy(&self, req: Request<Full<Bytes>>) -> Result<Response<Body>> {
        let method = req.method().clone();
        let path = req.uri().path().to_string();
        let host = Self::request_host(&req);
        let query = req.uri().query().map(|q| q.to_string());

        tracing::info!(path = %path, method = %method, "SSE streaming proxy request");

        // Route match
        let route = self.router.find_route(&host, &method, &path).map_err(|e| {
            tracing::warn!(path = %path, error = %e, "No route for SSE");
            Error::RouteNotFound(format!("No route for SSE path: {path}"))
        })?;

        // Select upstream instance (convention routes derive it from the host)
        let (upstream_key, conv_rewrite) = self
            .resolve_upstream_with_path(&route, &host, &path)
            .await?;
        let instance = self.select_stream_instance(&upstream_key).map_err(|e| {
            tracing::error!(upstream = %upstream_key, error = %e, "No upstream for SSE");
            Error::NoHealthyUpstream
        })?;

        // Counted from here: any way out of this function that does not hand
        // the count to the response body gives it up.
        let connection = InstanceConnection::open_stream(&instance, &self.sse_active_count);

        // Build upstream URL with path rewriting + query string
        let upstream_path = Self::compute_upstream_path(&route, &path, &conv_rewrite);
        let mut upstream_url = format!("{}{}", instance.base_url(), upstream_path);
        if let Some(ref qs) = query {
            upstream_url = format!("{upstream_url}?{qs}");
        }

        // Decompose request — preserve body for POST SSE
        let (parts, body) = req.into_parts();

        let mut upstream_builder = http::Request::builder()
            .method(&parts.method)
            .uri(&upstream_url);

        // Forward all relevant headers
        let forward_headers = [
            "accept",
            "last-event-id",
            "authorization",
            "cookie",
            "content-type",
            "content-length",
            "x-forwarded-for",
            "x-forwarded-proto",
            "x-forwarded-host",
            "x-real-ip",
            "host",
            "user-agent",
            "cache-control",
        ];
        for name in &forward_headers {
            if let Some(val) = parts.headers.get(*name) {
                upstream_builder = upstream_builder.header(*name, val);
            }
        }

        // Ensure Accept header is set
        if parts.headers.get("accept").is_none() {
            upstream_builder = upstream_builder.header("accept", "text/event-stream");
        }

        let mut upstream_req = upstream_builder
            .body(octopus_proxy::body::full_body(body))
            .map_err(|e| Error::Internal(format!("Failed to build SSE upstream request: {e}")))?;

        // An https origin is usually picked by name, so it is sent its own, as
        // on an ordinary request. The client fills in a missing Host.
        if instance.is_tls() && !self.proxy.config().preserve_host {
            upstream_req.headers_mut().remove(http::header::HOST);
        }

        // Connect to upstream with timeout
        let upstream_resp = self
            .proxy
            .client()
            .send_dedicated(upstream_req, &instance, std::time::Duration::from_secs(10))
            .await
            .map_err(|e| match e {
                Error::UpstreamTimeout => {
                    Error::UpstreamConnection("SSE upstream connect timeout".to_string())
                }
                e => Error::UpstreamConnection(format!("SSE upstream failed: {e}")),
            })?;

        let status = upstream_resp.status();
        if !status.is_success() {
            tracing::warn!(status = %status, path = %path, "SSE upstream returned non-success");
        }

        let live = is_live_body(upstream_resp.headers(), "text/event-stream");
        let mut response = if live {
            let mut response = upstream_resp.map(streaming);
            response.extensions_mut().insert(LiveBody);
            response
        } else {
            self.stream_or_collect(Some(&parts), upstream_resp).await?
        };

        connection.follow(&mut response);

        // Ensure SSE headers are set even if upstream didn't set them
        let headers = response.headers_mut();
        if !headers.contains_key("content-type") {
            headers.insert(
                http::header::CONTENT_TYPE,
                "text/event-stream".parse().unwrap(),
            );
        }
        if !headers.contains_key("cache-control") {
            headers.insert(http::header::CACHE_CONTROL, "no-cache".parse().unwrap());
        }

        // Rewrite redirect headers for proxy-mode routes.
        Self::apply_redirect_rewrite(
            &route,
            &host,
            Some(&format!("{}:{}", instance.address, instance.port)),
            headers,
        );

        // Record the SSE connection start
        self.metrics_collector.record_request(
            &format!("SSE {path}"),
            std::time::Duration::ZERO,
            RequestOutcome::Success,
        );

        Ok(response)
    }

    /// Handle gRPC proxy requests — transparent proxying over HTTP/2
    ///
    /// Called at the end of the middleware chain. The request body is
    /// `streamed`, message by message as the HTTP/2 connection asks for it, so
    /// streaming RPCs work; it is in `req` only when a middleware needed it.
    /// Routes gRPC requests to upstream services via HTTP/2 connections.
    async fn handle_grpc_proxy(
        &self,
        req: Request<Full<Bytes>>,
        streamed: Option<StreamingBody>,
    ) -> Result<Response<Body>> {
        let method = req.method().clone();
        let path = req.uri().path().to_string();
        let host = Self::request_host(&req);

        info!(path = %path, "gRPC proxy request");

        // Only POST is valid for gRPC
        if method != http::Method::POST {
            let resp = octopus_protocols::GrpcHandler::error_response(
                octopus_protocols::grpc::status_codes::UNIMPLEMENTED,
                "Only POST method is allowed for gRPC",
            )?;
            return Ok(resp.map(Either::Left));
        }

        // Parse service/method from path
        let (service, rpc_method) = match octopus_protocols::GrpcHandler::parse_grpc_path(&path) {
            Some(parsed) => parsed,
            None => {
                let resp = octopus_protocols::GrpcHandler::error_response(
                    octopus_protocols::grpc::status_codes::UNIMPLEMENTED,
                    "Invalid gRPC path format",
                )?;
                return Ok(resp.map(Either::Left));
            }
        };

        debug!(service = %service, method = %rpc_method, "Routing gRPC request");

        // Route to upstream — first check explicit gRPC services map, then fall back to router
        let route = self.router.find_route(&host, &method, &path).map_err(|e| {
            warn!(service = %service, error = %e, "No route for gRPC service");
            Error::RouteNotFound(format!("No route for gRPC service: {service}"))
        })?;

        let (upstream_key, conv_rewrite) = self
            .resolve_upstream_with_path(&route, &host, &path)
            .await?;
        let instance = self.select_stream_instance(&upstream_key).map_err(|e| {
            error!(upstream = %upstream_key, error = %e, "No upstream for gRPC");
            Error::NoHealthyUpstream
        })?;
        let connection = InstanceConnection::open(&instance);

        // Build upstream URL
        let upstream_base = instance.base_url();
        let upstream_path = Self::compute_upstream_path(&route, &path, &conv_rewrite);

        // Parse deadline from grpc-timeout header
        let deadline = req
            .headers()
            .get("grpc-timeout")
            .and_then(|v| v.to_str().ok())
            .and_then(octopus_protocols::GrpcHandler::parse_grpc_timeout);

        // Build upstream gRPC headers
        let upstream_headers = octopus_protocols::grpc::build_grpc_upstream_headers(req.headers());

        let (parts, body) = req.into_parts();

        // For the message of an over-limit error; the body enforces it.
        let limit = self
            .body_size_limit(&parts, parts.uri.path())
            .map(|max| max as u64);
        let body = streamed
            .unwrap_or_else(|| StreamingBody::new(octopus_proxy::body::box_body(body), None));
        let progress = body.progress();

        // Build the upstream request
        let upstream_uri: http::Uri = format!("{upstream_base}{upstream_path}")
            .parse()
            .map_err(|e| Error::InvalidRequest(format!("Invalid upstream URI: {e}")))?;

        let mut upstream_req = Request::builder()
            .method(http::Method::POST)
            .uri(upstream_uri)
            .body(body.into_upstream_body())
            .map_err(|e| Error::InvalidRequest(format!("Failed to build upstream request: {e}")))?;

        // Copy headers
        *upstream_req.headers_mut() = upstream_headers;

        // Send via HTTP/2 with optional deadline
        let proxy = self.proxy.clone();
        let result = if let Some(deadline_duration) = deadline {
            // Remaining deadline propagation
            let remaining = format!("{}m", deadline_duration.as_millis());
            upstream_req
                .headers_mut()
                .insert("grpc-timeout", remaining.parse().unwrap());

            tokio::time::timeout(
                deadline_duration,
                proxy.client().send_h2_body(upstream_req, &instance),
            )
            .await
        } else {
            // Default 30s timeout
            tokio::time::timeout(
                std::time::Duration::from_secs(30),
                proxy.client().send_h2_body(upstream_req, &instance),
            )
            .await
        };

        match result {
            Ok(Ok(resp)) => {
                let status = resp.status();
                debug!(
                    service = %service,
                    rpc_method = %rpc_method,
                    status = %status,
                    "gRPC upstream response received"
                );

                // A gRPC response streams back as it arrives. Anything else the
                // upstream answers is treated as on an ordinary request.
                let mut response = if is_live_body(resp.headers(), "application/grpc") {
                    let mut response = resp.map(streaming);
                    response.extensions_mut().insert(LiveBody);
                    response
                } else {
                    self.stream_or_collect(Some(&parts), resp).await?
                };
                connection.follow(&mut response);

                // Rewrite redirect headers for proxy-mode routes.
                Self::apply_redirect_rewrite(
                    &route,
                    &host,
                    Some(&format!("{}:{}", instance.address, instance.port)),
                    response.headers_mut(),
                );
                Ok(response)
            }
            Ok(Err(e)) => {
                // The request stream can fail on the client's side before the
                // upstream answers: a message over the limit, or the client
                // went away. Neither is the upstream's fault.
                let (code, message) = match progress.outcome() {
                    StreamOutcome::LimitExceeded => {
                        warn!(service = %service, error = %e, "gRPC message over the size limit");
                        (
                            octopus_protocols::grpc::status_codes::RESOURCE_EXHAUSTED,
                            match limit {
                                Some(max) => format!("message larger than {max} bytes"),
                                None => "message too large".to_string(),
                            },
                        )
                    }
                    StreamOutcome::ClientError => {
                        warn!(service = %service, error = %e, "gRPC request stream broken off");
                        (
                            octopus_protocols::grpc::status_codes::CANCELLED,
                            "request stream ended abnormally".to_string(),
                        )
                    }
                    _ => {
                        error!(service = %service, error = %e, "gRPC upstream error");
                        (
                            octopus_protocols::grpc::status_codes::UNAVAILABLE,
                            format!("Upstream unavailable: {e}"),
                        )
                    }
                };
                let resp = octopus_protocols::GrpcHandler::error_response(code, &message)?;
                Ok(resp.map(Either::Left))
            }
            Err(_) => {
                warn!(service = %service, "gRPC deadline exceeded");
                let resp = octopus_protocols::GrpcHandler::error_response(
                    octopus_protocols::grpc::status_codes::DEADLINE_EXCEEDED,
                    "Deadline exceeded",
                )?;
                Ok(resp.map(Either::Left))
            }
        }
    }

    /// Select an instance for a WebSocket, an SSE stream or a gRPC call.
    ///
    /// These connect to the upstream by themselves and tell its circuit
    /// breaker nothing. So they pass an instance over only while it refuses
    /// requests, not until its circuit is closed: with no other requests to
    /// close it, that would be for good. With every instance refusing, they
    /// try one all the same.
    fn select_stream_instance(&self, upstream_key: &str) -> Result<UpstreamInstance> {
        self.router
            .select_ranked_instance(upstream_key, "", |i| !self.proxy.is_available(i))
    }

    /// Handle the actual proxying logic (called after middleware)
    ///
    /// `streamed` carries the client's body when it is being streamed; `req`
    /// then has an empty placeholder body and the request is sent once, with
    /// no retry. Otherwise `req` holds the buffered body and the proxy may
    /// retry it. Either way the upstream attempt is bounded by the route's
    /// `timeout`, falling back to `gateway.request_timeout`.
    async fn handle_proxy_request(
        &self,
        mut req: Request<Full<Bytes>>,
        streamed: Option<StreamingBody>,
    ) -> Result<Response<Body>> {
        let start_time = Instant::now();
        let method = req.method().clone();
        let path = req.uri().path().to_string();
        let host = Self::request_host(&req);

        // The request as it reached the end of the chain, for the middleware
        // to decide whether they need the response body.
        let req_head =
            (self.stream_response_bodies && !self.middleware_chain.is_empty()).then(|| {
                let (parts, body) = std::mem::take(&mut req).into_parts();
                let head = parts.clone();
                req = Request::from_parts(parts, body);
                head
            });

        // In the metric until the upstream has answered. Any other way out of
        // this function gives it up too, a client that leaves included.
        let active = ActiveConnection::new(&self.metrics_collector);

        // Find matching route
        let route = match self.router.find_route(&host, &method, &path) {
            Ok(route) => route,
            Err(e) => {
                let latency = start_time.elapsed();
                warn!(
                    method = %method,
                    path = %path,
                    error = %e,
                    "No route found"
                );

                // Record failed request
                self.metrics_collector
                    .record_request(&path, latency, RequestOutcome::Error);
                self.activity_log.record(
                    method.clone(),
                    path.clone(),
                    StatusCode::NOT_FOUND,
                    latency,
                    "none".to_string(),
                );

                return self.error_response_body(StatusCode::NOT_FOUND, "Route not found");
            }
        };

        debug!(
            upstream = %route.upstream_name,
            "Route matched"
        );

        // Get upstream instance (convention routes derive it from the host)
        let (upstream_key, conv_rewrite) = self
            .resolve_upstream_with_path(&route, &host, &path)
            .await?;
        // One whose circuit breaker lets this request through.
        let selected = self.router.select_admitted_instance(
            &upstream_key,
            "",
            |instance| self.proxy.is_available(instance),
            |instance| self.proxy.admit(instance),
        );
        let (instance, admission) = match selected {
            Ok(selected) => selected,
            Err(e) => {
                let latency = start_time.elapsed();
                error!(
                    upstream = %route.upstream_name,
                    error = %e,
                    "Failed to select upstream instance"
                );

                // Record failed request
                self.metrics_collector
                    .record_request(&path, latency, RequestOutcome::Error);
                self.activity_log.record(
                    method.clone(),
                    path.clone(),
                    StatusCode::SERVICE_UNAVAILABLE,
                    latency,
                    route.upstream_name.clone(),
                );

                return self.error_response_body(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "No healthy upstream available",
                );
            }
        };

        debug!(
            instance_id = %instance.id,
            address = %instance.address,
            port = instance.port,
            "Upstream instance selected"
        );

        // Counted from here, once however often the proxy retries (it stays
        // on this instance). An error or a client that leaves gives it up.
        let connection = InstanceConnection::open(&instance);

        // Apply path rewriting (strip_prefix / add_prefix) before proxying
        let upstream_path = Self::compute_upstream_path(&route, &path, &conv_rewrite);
        if upstream_path != path {
            // Rebuild the URI with the rewritten path
            let mut parts = req.uri().clone().into_parts();
            let query = req
                .uri()
                .query()
                .map(|q| format!("?{q}"))
                .unwrap_or_default();
            parts.path_and_query = Some(
                format!("{upstream_path}{query}")
                    .parse()
                    .unwrap_or_else(|_| http::uri::PathAndQuery::from_static("/")),
            );
            if let Ok(new_uri) = http::Uri::from_parts(parts) {
                *req.uri_mut() = new_uri;
            }
        }

        // Proxy the request: a buffered body with retry support, a streamed
        // one in a single attempt.
        let (result, progress) = match streamed {
            Some(body) => {
                if http_body::Body::size_hint(req.body()).exact() != Some(0) {
                    warn!(
                        path = %path,
                        "A middleware set a body on a streamed request; forwarding the client's body"
                    );
                }
                let progress = body.progress();
                let (parts, _) = req.into_parts();
                let result = self
                    .proxy
                    .proxy_streaming_admitted(
                        Request::from_parts(parts, body),
                        &instance,
                        route.timeout,
                        admission,
                    )
                    .await;
                (result, Some(progress))
            }
            None => (
                self.proxy
                    .proxy_with_retry_admitted(req, &instance, route.timeout, admission)
                    .await,
                None,
            ),
        };
        // The response head is in. Stream its body to the client unless a
        // middleware needs it, in which case read it into memory now.
        let result = match result {
            Ok(response) => self.stream_or_collect(req_head.as_ref(), response).await,
            Err(e) => Err(e),
        };
        let latency = start_time.elapsed();

        drop(active);

        match result {
            Ok(response) => {
                let status = response.status();
                let outcome = if status.is_success() {
                    RequestOutcome::Success
                } else {
                    RequestOutcome::Error
                };

                // Record successful request
                self.metrics_collector
                    .record_request(&path, latency, outcome);
                self.activity_log.record(
                    method.clone(),
                    path.clone(),
                    status,
                    latency,
                    route.upstream_name.clone(),
                );

                info!(
                    method = %method,
                    path = %path,
                    status = status.as_u16(),
                    latency_ms = %latency.as_millis(),
                    "Request completed"
                );

                // Rewrite redirect headers for proxy-mode routes before returning.
                let mut response = response;
                connection.follow(&mut response);
                Self::apply_redirect_rewrite(
                    &route,
                    &host,
                    Some(&format!("{}:{}", instance.address, instance.port)),
                    response.headers_mut(),
                );

                Ok(response)
            }
            Err(e) => {
                // A streamed body can fail on the client's side: it grew past
                // max_body_size (413), or the client broke it off (400).
                let client_failure = progress.as_ref().and_then(|p| match p.outcome() {
                    StreamOutcome::LimitExceeded => {
                        Some((StatusCode::PAYLOAD_TOO_LARGE, p.bytes()))
                    }
                    StreamOutcome::ClientError => Some((StatusCode::BAD_REQUEST, p.bytes())),
                    _ => None,
                });

                // Record failed request
                self.metrics_collector
                    .record_request(&path, latency, RequestOutcome::Error);
                self.activity_log.record(
                    method.clone(),
                    path.clone(),
                    client_failure.map_or(StatusCode::BAD_GATEWAY, |(status, _)| status),
                    latency,
                    route.upstream_name.clone(),
                );

                if let Some((status, received)) = client_failure {
                    warn!(
                        method = %method,
                        path = %path,
                        status = status.as_u16(),
                        bytes_forwarded = received,
                        error = %e,
                        "Streamed request body aborted"
                    );
                    if status == StatusCode::PAYLOAD_TOO_LARGE {
                        if let Some(limits) = self.request_limits.as_deref() {
                            let violation = octopus_middleware::LimitViolation::BodyTooLarge {
                                len: usize::try_from(received).unwrap_or(usize::MAX),
                                max: route
                                    .max_body_size
                                    .unwrap_or_else(|| limits.max_body_size()),
                            };
                            return Ok(limits.violation_response(&violation).map(Either::Left));
                        }
                    }
                    return self.error_response_body(status, "Failed to read request body");
                }

                error!(
                    method = %method,
                    path = %path,
                    error = %e,
                    latency_ms = %latency.as_millis(),
                    "Proxy error"
                );
                self.error_response_body(StatusCode::BAD_GATEWAY, "Upstream error")
            }
        }
    }

    /// Rewrite redirect-bearing response headers for proxy-mode routes.
    ///
    /// For routes with `proxy.rewrite_redirects == true` this re-adds the
    /// external prefix that was stripped on the request to `Location`,
    /// `Content-Location`, and `Refresh` headers, and optionally rewrites the
    /// `Path=` attribute of all `Set-Cookie` headers when
    /// `proxy.rewrite_cookie_path == true`. No-op for routes without a
    /// `ProxySpec` or when the flag is off.
    fn apply_redirect_rewrite(
        route: &Route,
        gateway_host: &str,
        instance_authority: Option<&str>,
        headers: &mut http::HeaderMap,
    ) {
        let Some(proxy) = route.proxy.as_ref() else {
            return;
        };
        if !proxy.rewrite_redirects && !proxy.rewrite_cookie_path {
            return;
        }

        // The prefix that was stripped on the inbound request (empty for passthrough).
        let external_prefix = match proxy.path_mode {
            octopus_router::PathMode::Passthrough => String::new(),
            octopus_router::PathMode::Strip => route.strip_prefix.clone().unwrap_or_default(),
        };

        // Upstream authority: external origin takes precedence over in-cluster instance.
        let upstream_authority = proxy
            .origin
            .as_ref()
            .map(|o| format!("{}:{}", o.host, o.port))
            .or_else(|| instance_authority.map(str::to_string));

        let rw = RedirectRewrite {
            external_prefix,
            upstream_authority,
            gateway_scheme: "https".to_string(),
            gateway_authority: gateway_host.to_string(),
        };

        if proxy.rewrite_redirects {
            // Rewrite Location and Content-Location.
            for name in [http::header::LOCATION, http::header::CONTENT_LOCATION] {
                if let Some(val) = headers.get(&name).and_then(|v| v.to_str().ok()) {
                    if let Some(new_val) = rw.rewrite_location(val) {
                        if let Ok(hv) = http::HeaderValue::from_str(&new_val) {
                            headers.insert(name, hv);
                        }
                    }
                }
            }

            // Rewrite Refresh header.
            let refresh_name = http::header::HeaderName::from_static("refresh");
            if let Some(val) = headers.get(&refresh_name).and_then(|v| v.to_str().ok()) {
                if let Some(new_val) = rw.rewrite_refresh(val) {
                    if let Ok(hv) = http::HeaderValue::from_str(&new_val) {
                        headers.insert(refresh_name, hv);
                    }
                }
            }
        }

        if proxy.rewrite_cookie_path {
            // Collect raw HeaderValues first — before remove — so non-UTF-8 cookies
            // are never lost. After remove we re-append each value, rewriting only
            // those that are valid UTF-8 and carry a Path= attribute.
            let raw_cookies: Vec<http::HeaderValue> = headers
                .get_all(http::header::SET_COOKIE)
                .iter()
                .cloned()
                .collect();

            if !raw_cookies.is_empty() {
                headers.remove(http::header::SET_COOKIE);
                for raw in raw_cookies {
                    match raw.to_str() {
                        Ok(s) => {
                            // Valid UTF-8: attempt a Path= rewrite. If rewrite succeeds
                            // and produces a valid header value, use the rewritten form;
                            // otherwise fall back to the original raw value unchanged.
                            let appended = rw
                                .rewrite_cookie_path(s)
                                .and_then(|new_val| http::HeaderValue::from_str(&new_val).ok());
                            headers.append(http::header::SET_COOKIE, appended.unwrap_or(raw));
                        }
                        Err(_) => {
                            // Non-UTF-8 bytes: preserve the raw value without modification.
                            headers.append(http::header::SET_COOKIE, raw);
                        }
                    }
                }
            }
        }
    }

    /// Create a buffered error response
    fn error_response(&self, status: StatusCode, message: &str) -> Result<Response<Full<Bytes>>> {
        Response::builder()
            .status(status)
            .header("content-type", "text/plain")
            .body(Full::new(Bytes::from(message.to_string())))
            .map_err(|e| Error::Internal(format!("Failed to build error response: {e}")))
    }

    /// [`error_response`](Self::error_response) with the handler's body type.
    fn error_response_body(&self, status: StatusCode, message: &str) -> Result<Response<Body>> {
        self.error_response(status, message)
            .map(|r| r.map(Either::Left))
    }

    /// Whether to stream this upstream response's body to the client: response
    /// streaming is on, and no middleware in the chain needs the body for
    /// `req_head` (the request as it reached the end of the chain, `None` when
    /// there is no chain).
    fn should_stream_response(
        &self,
        req_head: Option<&http::request::Parts>,
        resp: &http::response::Parts,
    ) -> bool {
        if !self.stream_response_bodies {
            return false;
        }
        req_head.is_none_or(|req| {
            !self
                .middleware_chain
                .iter()
                .any(|mw| mw.needs_response_body(req, resp))
        })
    }

    /// Pass an upstream response on with its body streamed, or read the body
    /// into memory first when [`should_stream_response`](Self::should_stream_response)
    /// says a middleware needs it.
    async fn stream_or_collect(
        &self,
        req_head: Option<&http::request::Parts>,
        response: Response<Incoming>,
    ) -> Result<Response<Body>> {
        let (parts, body) = response.into_parts();
        if self.should_stream_response(req_head, &parts) {
            debug!(
                status = parts.status.as_u16(),
                size_hint = ?http_body::Body::size_hint(&body).exact(),
                "Streaming response body to the client"
            );
            return Ok(Response::from_parts(parts, streaming(body)));
        }
        let bytes = body
            .collect()
            .await
            .map_err(|e| Error::UpstreamConnection(e.to_string()))?
            .to_bytes();
        Ok(Response::from_parts(parts, buffered(bytes)))
    }

    /// Create a streaming-typed error response (for use in contexts returning `Body`)
    #[allow(dead_code)]
    fn error_body_response(&self, status: StatusCode, message: &str) -> Result<Response<Body>> {
        Response::builder()
            .status(status)
            .header("content-type", "text/plain")
            .body(buffered(message.to_string()))
            .map_err(|e| Error::Internal(format!("Failed to build error response: {e}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use octopus_proxy::{HttpClient, ProxyConfig};
    use std::time::Duration;

    fn create_test_handler() -> RequestHandler {
        let router = Arc::new(Router::new());
        let client = HttpClient::with_timeout(Duration::from_secs(30));
        let proxy = Arc::new(HttpProxy::new(client, ProxyConfig::default()));
        let request_count = Arc::new(AtomicUsize::new(0));

        RequestHandler::new(router, proxy, request_count)
    }

    #[tokio::test]
    async fn test_handler_creation() {
        let handler = create_test_handler();
        assert_eq!(handler.request_count.load(Ordering::Relaxed), 0);
    }

    /// `octopus serve` enforces the admin session auth on the gateway listener,
    /// and a cloned handler (as a second listener gets) carries it too.
    #[tokio::test]
    async fn gateway_admin_api_enforces_session_auth() {
        let mut handler = create_test_handler();
        handler.set_admin_session_auth(Arc::new(octopus_admin::auth::AdminAuth::api_token_only(
            "tok",
            b"session-secret".to_vec(),
        )));

        let get = |token: Option<&str>| {
            let mut req = Request::builder()
                .method(http::Method::GET)
                .uri("/admin/api/routes");
            if let Some(token) = token {
                req = req.header(octopus_admin::auth::ADMIN_TOKEN_HEADER, token);
            }
            req.body(Full::new(Bytes::new())).unwrap()
        };

        let resp = handler.handle(get(None)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        let resp = handler.handle(get(Some("nope"))).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        let resp = handler.handle(get(Some("tok"))).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let cloned = handler.clone();
        let resp = cloned.handle(get(None)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        let resp = cloned.handle(get(Some("tok"))).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    /// A handler with a FARP handler wired, so FARP paths have something to
    /// answer them on the roles that serve them.
    fn farp_test_handler() -> RequestHandler {
        let router = Arc::new(Router::new());
        let client = HttpClient::with_timeout(Duration::from_secs(30));
        let proxy = Arc::new(HttpProxy::new(client, ProxyConfig::default()));
        let farp = Arc::new(FarpApiHandler::new(Arc::new(
            octopus_farp::SchemaRegistry::new(),
        )));
        RequestHandler::with_features(
            router,
            proxy,
            Arc::new(AtomicUsize::new(0)),
            Arc::new([]),
            Some(farp),
            Arc::new([]),
        )
    }

    fn get(path: &str) -> Request<Full<Bytes>> {
        Request::builder()
            .method(http::Method::GET)
            .uri(path)
            .body(Full::new(Bytes::new()))
            .unwrap()
    }

    async fn body_json(resp: Response<Body>) -> serde_json::Value {
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).expect("JSON body")
    }

    /// Every internal path the gateway intercepts in 0.4.1.
    const INTERNAL_PATHS: &[&str] = &[
        "/admin/api/routes",
        "/__admin/api/routes",
        "/metrics",
        "/__metrics",
        "/_farp/v1/services",
        "/__farp/services",
        "/__/farp/services",
        "/farp/services",
        "/swagger",
        "/docs",
        "/redoc",
    ];

    #[tokio::test]
    async fn public_role_does_not_serve_admin_metrics_or_farp() {
        let mut handler = farp_test_handler();
        assert_eq!(handler.listener_role(), ListenerRole::Combined);

        let resp = handler.handle(get("/admin/api/routes")).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(body_json(resp).await.is_array());
        for path in INTERNAL_PATHS {
            let resp = handler.handle(get(path)).await.unwrap();
            assert_ne!(resp.status(), StatusCode::NOT_FOUND, "Combined {path}");
        }

        handler.set_listener_role(ListenerRole::Public);
        assert_eq!(handler.listener_role(), ListenerRole::Public);
        for path in INTERNAL_PATHS {
            let resp = handler.handle(get(path)).await.unwrap();
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "Public {path}");
        }
    }

    /// On the public role an internal path is an ordinary path: a route the
    /// operator declared for it is matched like any other.
    #[tokio::test]
    async fn public_role_routes_internal_paths_through_the_router() {
        let mut handler = farp_test_handler();
        handler.set_listener_role(ListenerRole::Public);
        handler
            .router
            .add_route(
                octopus_router::RouteBuilder::new()
                    .method(http::Method::GET)
                    .path("/metrics")
                    .upstream_name("missing-upstream")
                    .build()
                    .unwrap(),
            )
            .unwrap();

        // The route matches, so the request reaches upstream selection rather
        // than the built-in metrics endpoint (200) or a route miss (404).
        let resp = handler.handle(get("/metrics")).await;
        match resp {
            Ok(resp) => {
                assert_ne!(resp.status(), StatusCode::OK);
                assert_ne!(resp.status(), StatusCode::NOT_FOUND);
            }
            Err(e) => assert!(
                !matches!(e, Error::RouteNotFound(_)),
                "route should match, got {e}"
            ),
        }
    }

    #[tokio::test]
    async fn private_role_rejects_proxy_paths() {
        let mut handler = farp_test_handler();
        let mut cluster = UpstreamCluster::new("up");
        cluster.add_instance(UpstreamInstance::new("u1", "127.0.0.1", 1));
        handler.router.register_upstream(cluster);
        handler
            .router
            .add_route(
                octopus_router::RouteBuilder::new()
                    .method(http::Method::GET)
                    .path("/api/x")
                    .upstream_name("up")
                    .build()
                    .unwrap(),
            )
            .unwrap();

        handler.set_listener_role(ListenerRole::Private);
        for req in [
            get("/api/x"),
            get("/no-such-route"),
            Request::builder()
                .uri("/api/x")
                .header(http::header::ACCEPT, "text/event-stream")
                .body(Full::new(Bytes::new()))
                .unwrap(),
            Request::builder()
                .uri("/api/x")
                .header(http::header::CONTENT_TYPE, "application/grpc")
                .body(Full::new(Bytes::new()))
                .unwrap(),
        ] {
            let resp = handler.handle(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::NOT_FOUND);
            let body = body_json(resp).await;
            assert_eq!(body["error"], "not_found");
            assert_eq!(
                body["message"],
                "the admin listener serves only admin, FARP, metrics and probe endpoints"
            );
        }
    }

    /// A FARP handler that requires a token, on a handler with the given role.
    fn farp_token_handler(role: ListenerRole) -> RequestHandler {
        let router = Arc::new(Router::new());
        let client = HttpClient::with_timeout(Duration::from_secs(30));
        let proxy = Arc::new(HttpProxy::new(client, ProxyConfig::default()));
        let farp = Arc::new(
            FarpApiHandler::new(Arc::new(octopus_farp::SchemaRegistry::new()))
                .with_registration_token(Some("farp-tok")),
        );
        let mut handler = RequestHandler::with_features(
            router,
            proxy,
            Arc::new(AtomicUsize::new(0)),
            Arc::new([]),
            Some(farp),
            Arc::new([]),
        );
        handler.set_listener_role(role);
        handler
    }

    /// Every FARP alias reaches the same token check, on both roles that
    /// serve FARP.
    #[tokio::test]
    async fn farp_token_is_enforced_on_every_alias() {
        for role in [ListenerRole::Combined, ListenerRole::Private] {
            let handler = farp_token_handler(role);
            for prefix in ["/_farp/v1", "/__farp", "/__/farp", "/farp"] {
                let path = format!("{prefix}/heartbeat/nope");
                let put = |header: Option<(&str, &str)>| {
                    let mut builder = Request::builder().method(http::Method::PUT).uri(&path);
                    if let Some((name, value)) = header {
                        builder = builder.header(name, value);
                    }
                    builder
                        .body(Full::new(Bytes::from(r#"{"status":"healthy"}"#)))
                        .unwrap()
                };

                let resp = handler.handle(put(None)).await.unwrap();
                assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "{role:?} {path}");
                assert_eq!(
                    resp.headers().get(http::header::WWW_AUTHENTICATE).unwrap(),
                    "Bearer realm=\"octopus-farp\""
                );

                // With the token the request reaches the handler: an unknown
                // instance answers 404 so the caller re-registers.
                for header in [
                    ("authorization", "Bearer farp-tok"),
                    ("x-octopus-farp-token", "farp-tok"),
                ] {
                    let resp = handler.handle(put(Some(header))).await.unwrap();
                    assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{role:?} {path}");
                    assert_eq!(body_json(resp).await["action"], "re-register");
                }

                let resp = handler
                    .handle(get(&format!("{prefix}/services")))
                    .await
                    .unwrap();
                assert_eq!(resp.status(), StatusCode::OK, "{role:?} {prefix}");
            }
        }
    }

    fn ws_upgrade(path: &str) -> Request<Full<Bytes>> {
        Request::builder()
            .method(http::Method::GET)
            .uri(path)
            .header(http::header::UPGRADE, "websocket")
            .header(http::header::CONNECTION, "Upgrade")
            .header(http::header::SEC_WEBSOCKET_VERSION, "13")
            .header(http::header::SEC_WEBSOCKET_KEY, "dGhlIHNhbXBsZSBub25jZQ==")
            .body(Full::new(Bytes::new()))
            .unwrap()
    }

    /// The admin WebSocket is an admin path, so on the public role an upgrade
    /// to it goes through the router like any other request and, with no
    /// route, answers 404 (the accept loop maps `RouteNotFound` to 404).
    #[tokio::test]
    async fn public_role_routes_admin_websocket_upgrade() {
        let mut handler = farp_test_handler();

        // Combined: the admin handler takes it, so it is never a route miss.
        let combined = handler.handle(ws_upgrade("/admin/ws")).await.unwrap();
        assert_ne!(combined.status(), StatusCode::NOT_FOUND);

        handler.set_listener_role(ListenerRole::Public);
        for path in ["/admin/ws", "/__admin/ws"] {
            match handler.handle(ws_upgrade(path)).await {
                Err(e @ Error::RouteNotFound(_)) => {
                    assert_eq!(e.to_status_code(), StatusCode::NOT_FOUND, "{path}")
                }
                Err(e) => panic!("{path}: expected a route miss, got {e}"),
                Ok(resp) => panic!("{path}: expected a route miss, got {}", resp.status()),
            }
        }
    }

    /// A WebSocket upgrade is proxied traffic, which the private role never
    /// serves: it gets the JSON 404 fallback, not the WebSocket proxy.
    #[tokio::test]
    async fn private_role_rejects_websocket_upgrade_to_proxy_path() {
        let mut handler = farp_test_handler();
        let mut cluster = UpstreamCluster::new("up");
        cluster.add_instance(UpstreamInstance::new("u1", "127.0.0.1", 1));
        handler.router.register_upstream(cluster);
        handler
            .router
            .add_route(
                octopus_router::RouteBuilder::new()
                    .method(http::Method::GET)
                    .path("/ws")
                    .upstream_name("up")
                    .build()
                    .unwrap(),
            )
            .unwrap();
        handler.set_listener_role(ListenerRole::Private);

        let resp = handler.handle(ws_upgrade("/ws")).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let body = body_json(resp).await;
        assert_eq!(body["error"], "not_found");
        assert_eq!(body["message"], PRIVATE_NOT_FOUND_MESSAGE);
    }

    #[tokio::test]
    async fn private_role_serves_admin_and_metrics() {
        let mut handler = farp_test_handler();
        handler.set_listener_role(ListenerRole::Private);

        let resp = handler.handle(get("/admin/api/routes")).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let resp = handler.handle(get("/metrics")).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        for path in INTERNAL_PATHS {
            let resp = handler.handle(get(path)).await.unwrap();
            assert_ne!(resp.status(), StatusCode::NOT_FOUND, "Private {path}");
        }
    }

    // ---- request limits on the paths that read the whole body ----

    /// A body of `len` bytes in 1 KiB chunks with no Content-Length and no
    /// exact size hint: only a limit applied while reading can bound it.
    fn chunked_body(
        len: usize,
    ) -> http_body_util::StreamBody<
        impl futures::Stream<
            Item = std::result::Result<http_body::Frame<Bytes>, std::convert::Infallible>,
        >,
    > {
        let frames = (0..len.div_ceil(1024)).map(move |i| {
            let n = 1024.min(len - i * 1024);
            Ok(http_body::Frame::data(Bytes::from(vec![b'b'; n])))
        });
        http_body_util::StreamBody::new(futures::stream::iter(frames))
    }

    fn limit_bodies_to(handler: &mut RequestHandler, max_body_size: usize) {
        handler.set_request_limits(Some(octopus_middleware::RequestLimits::with_config(
            octopus_middleware::RequestLimitsConfig {
                max_body_size,
                ..Default::default()
            },
        )));
    }

    /// The admin API reads its request body within the gateway's limits:
    /// declared or not, an oversize body is answered 413 rather than read
    /// whole. A body within the limit still reaches the admin handler.
    #[tokio::test]
    async fn admin_request_body_is_bounded() {
        let mut handler = farp_test_handler();
        handler.set_listener_role(ListenerRole::Private);
        limit_bodies_to(&mut handler, 64);

        let req = Request::post("/admin/api/routes")
            .header(http::header::CONTENT_TYPE, "application/json")
            .body(chunked_body(4096))
            .unwrap();
        let resp = handler.handle(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);

        let req = Request::post("/admin/api/routes")
            .header(http::header::CONTENT_LENGTH, 4096)
            .body(Full::new(Bytes::from(vec![b'b'; 4096])))
            .unwrap();
        let resp = handler.handle(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);

        // Within the limit: the admin API answers (here, rejecting the JSON).
        let req = Request::post("/admin/api/routes")
            .header(http::header::CONTENT_TYPE, "application/json")
            .body(chunked_body(16))
            .unwrap();
        let resp = handler.handle(req).await.unwrap();
        assert_ne!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    /// An SSE request's body is read within the limits before the upstream is
    /// contacted; an oversize one gets 413 and never reaches the upstream.
    #[tokio::test]
    async fn sse_request_body_is_bounded() {
        let upstream = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_raw("data: hi\n\n", "text/event-stream"),
            )
            .mount(&upstream)
            .await;
        let mut handler = create_test_handler();
        let addr = *upstream.address();
        let mut cluster = UpstreamCluster::new("up");
        cluster.add_instance(UpstreamInstance::new(
            "u1",
            addr.ip().to_string(),
            addr.port(),
        ));
        handler.router.register_upstream(cluster);
        handler
            .router
            .add_route(
                octopus_router::RouteBuilder::new()
                    .method(http::Method::POST)
                    .path("/events")
                    .upstream_name("up")
                    .build()
                    .unwrap(),
            )
            .unwrap();
        limit_bodies_to(&mut handler, 64);

        let sse = |body| {
            Request::post("http://gateway.test/events")
                .header(http::header::ACCEPT, "text/event-stream")
                .body(body)
                .unwrap()
        };
        let resp = handler.handle(sse(chunked_body(4096))).await.unwrap();
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert!(
            upstream.received_requests().await.unwrap().is_empty(),
            "an oversize SSE body never reaches the upstream"
        );

        let resp = handler.handle(sse(chunked_body(16))).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let received = upstream.received_requests().await.unwrap();
        assert_eq!(received.len(), 1);
        assert_eq!(received[0].body.len(), 16);
    }

    // ---- CORS on streamed responses ----

    const ALLOWED_ORIGIN: &str = "http://localhost:3330";

    /// The global CORS policy a dev gateway runs with: one allowed origin,
    /// credentials on.
    fn dev_cors() -> octopus_middleware::Cors {
        octopus_middleware::Cors::with_config(octopus_middleware::CorsConfig {
            allowed_origins: vec![ALLOWED_ORIGIN.to_string()],
            allow_credentials: true,
            ..Default::default()
        })
    }

    /// A handler with the dev CORS policy, routing `POST /events` to an SSE
    /// upstream. `route_cors` overrides the policy for that route.
    async fn sse_cors_handler(
        route_cors: Option<octopus_router::RouteCorsOverride>,
    ) -> (RequestHandler, wiremock::MockServer) {
        let upstream = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_raw("data: hi\n\n", "text/event-stream"),
            )
            .mount(&upstream)
            .await;
        let mut handler = create_test_handler();
        let addr = *upstream.address();
        let mut cluster = UpstreamCluster::new("up");
        cluster.add_instance(UpstreamInstance::new(
            "u1",
            addr.ip().to_string(),
            addr.port(),
        ));
        handler.router.register_upstream(cluster);
        handler
            .router
            .add_route(
                octopus_router::RouteBuilder::new()
                    .method(http::Method::POST)
                    .path("/events")
                    .upstream_name("up")
                    .cors(route_cors)
                    .build()
                    .unwrap(),
            )
            .unwrap();
        handler.middleware_chain = Arc::new([Arc::new(dev_cors())]);
        (handler, upstream)
    }

    fn sse_from(origin: &str) -> Request<Full<Bytes>> {
        Request::post("http://gateway.test/events")
            .header(http::header::ACCEPT, "text/event-stream")
            .header(http::header::ORIGIN, origin)
            .body(Full::new(Bytes::from(r#"{"message":"hi"}"#)))
            .unwrap()
    }

    fn header(resp: &Response<Body>, name: http::header::HeaderName) -> Option<&str> {
        resp.headers().get(name).and_then(|v| v.to_str().ok())
    }

    /// A streamed (SSE) response carries the CORS headers a buffered response
    /// gets, or a browser refuses every streamed chat.
    #[tokio::test]
    async fn sse_response_carries_cors_headers_for_allowed_origin() {
        let (handler, _upstream) = sse_cors_handler(None).await;

        let resp = handler.handle(sse_from(ALLOWED_ORIGIN)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            header(&resp, http::header::CONTENT_TYPE),
            Some("text/event-stream")
        );
        assert_eq!(
            header(&resp, http::header::ACCESS_CONTROL_ALLOW_ORIGIN),
            Some(ALLOWED_ORIGIN)
        );
        assert_eq!(
            header(&resp, http::header::ACCESS_CONTROL_ALLOW_CREDENTIALS),
            Some("true")
        );
        assert!(resp
            .headers()
            .contains_key(http::header::ACCESS_CONTROL_EXPOSE_HEADERS));
    }

    #[tokio::test]
    async fn sse_response_has_no_allow_origin_for_disallowed_origin() {
        let (handler, _upstream) = sse_cors_handler(None).await;

        let resp = handler
            .handle(sse_from("https://evil.example"))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            header(&resp, http::header::ACCESS_CONTROL_ALLOW_ORIGIN),
            None
        );
    }

    /// A route's own CORS override governs its streamed responses too.
    #[tokio::test]
    async fn sse_response_uses_the_route_cors_override() {
        let route_origin = "https://studio.example";
        let (handler, _upstream) = sse_cors_handler(Some(octopus_router::RouteCorsOverride {
            allowed_origins: vec![route_origin.to_string()],
            allowed_methods: vec!["POST".to_string()],
            allowed_headers: vec!["Content-Type".to_string()],
            allow_credentials: false,
            max_age: 60,
        }))
        .await;

        let resp = handler.handle(sse_from(route_origin)).await.unwrap();
        assert_eq!(
            header(&resp, http::header::ACCESS_CONTROL_ALLOW_ORIGIN),
            Some(route_origin)
        );
        assert_eq!(
            header(&resp, http::header::ACCESS_CONTROL_ALLOW_CREDENTIALS),
            None
        );

        // The global origin is not on the route's list.
        let resp = handler.handle(sse_from(ALLOWED_ORIGIN)).await.unwrap();
        assert_eq!(
            header(&resp, http::header::ACCESS_CONTROL_ALLOW_ORIGIN),
            None
        );
    }

    /// With no CORS policy configured, a streamed response gets no CORS
    /// headers, as a buffered one does not.
    #[tokio::test]
    async fn sse_response_has_no_cors_headers_without_a_policy() {
        let (mut handler, _upstream) = sse_cors_handler(None).await;
        handler.middleware_chain = Arc::new([]);

        let resp = handler.handle(sse_from(ALLOWED_ORIGIN)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            header(&resp, http::header::ACCESS_CONTROL_ALLOW_ORIGIN),
            None
        );
    }

    // ---- gRPC request bodies stream, with a per-message limit ----

    /// A gRPC message frame: uncompressed flag, 4-byte big-endian length,
    /// payload.
    fn grpc_frame(payload: &[u8]) -> Bytes {
        let mut m = vec![0u8];
        m.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        m.extend_from_slice(payload);
        Bytes::from(m)
    }

    /// An HTTP/2 (prior knowledge) gRPC echo upstream. Each stream waits for
    /// its first request frame, then answers and echoes every request frame
    /// back as it arrives, ending with `grpc-status: 0` trailers.
    async fn grpc_echo_upstream() -> std::net::SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let service = hyper::service::service_fn(
                        |req: Request<hyper::body::Incoming>| async move {
                            let mut body = req.into_body();
                            let first = body.frame().await;
                            let Some(Ok(first)) = first else {
                                return Ok::<_, std::convert::Infallible>(
                                    Response::builder()
                                        .status(500)
                                        .body(
                                            http_body_util::Empty::<Bytes>::new()
                                                .map_err(|never| match never {})
                                                .boxed(),
                                        )
                                        .unwrap(),
                                );
                            };
                            // Echo frames as they arrive, then the trailers.
                            let frames = futures::stream::unfold(
                                (Some(first), Some(body)),
                                |(first, body)| async move {
                                    if let Some(frame) = first {
                                        if let Ok(data) = frame.into_data() {
                                            return Some((
                                                Ok::<_, hyper::Error>(http_body::Frame::data(data)),
                                                (None, body),
                                            ));
                                        }
                                    }
                                    let mut body = body?;
                                    match body.frame().await {
                                        Some(Ok(frame)) => match frame.into_data() {
                                            Ok(data) => Some((
                                                Ok(http_body::Frame::data(data)),
                                                (None, Some(body)),
                                            )),
                                            Err(_) => Some((
                                                Ok(http_body::Frame::data(Bytes::new())),
                                                (None, Some(body)),
                                            )),
                                        },
                                        Some(Err(e)) => Some((Err(e), (None, None))),
                                        None => {
                                            let mut trailers = http::HeaderMap::new();
                                            trailers.insert(
                                                "grpc-status",
                                                http::HeaderValue::from_static("0"),
                                            );
                                            Some((
                                                Ok(http_body::Frame::trailers(trailers)),
                                                (None, None),
                                            ))
                                        }
                                    }
                                },
                            );
                            Ok(Response::builder()
                                .header(http::header::CONTENT_TYPE, "application/grpc")
                                .body(http_body_util::StreamBody::new(frames).boxed())
                                .unwrap())
                        },
                    );
                    let _ = hyper::server::conn::http2::Builder::new(
                        hyper_util::rt::TokioExecutor::new(),
                    )
                    .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                    .await;
                });
            }
        });
        addr
    }

    /// A handler routing `POST /pkg.Echo/Chat` to `upstream`, with request
    /// limits of `max_body_size` bytes.
    fn grpc_handler(upstream: std::net::SocketAddr, max_body_size: usize) -> RequestHandler {
        let mut handler = create_test_handler();
        let mut cluster = UpstreamCluster::new("up");
        cluster.add_instance(UpstreamInstance::new(
            "u1",
            upstream.ip().to_string(),
            upstream.port(),
        ));
        handler.router.register_upstream(cluster);
        handler
            .router
            .add_route(
                octopus_router::RouteBuilder::new()
                    .method(http::Method::POST)
                    .path("/pkg.Echo/Chat")
                    .upstream_name("up")
                    .build()
                    .unwrap(),
            )
            .unwrap();
        limit_bodies_to(&mut handler, max_body_size);
        handler
    }

    /// A gRPC request whose body is fed through the returned sender.
    fn grpc_call() -> (
        tokio::sync::mpsc::Sender<Bytes>,
        Request<
            impl http_body::Body<Data = Bytes, Error = std::convert::Infallible> + Send + 'static,
        >,
    ) {
        let (tx, rx) = tokio::sync::mpsc::channel::<Bytes>(4);
        let frames = futures::stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|b| {
                (
                    Ok::<_, std::convert::Infallible>(http_body::Frame::data(b)),
                    rx,
                )
            })
        });
        let req = Request::post("http://gateway.test/pkg.Echo/Chat")
            .header(http::header::CONTENT_TYPE, "application/grpc")
            .body(http_body_util::StreamBody::new(frames))
            .unwrap();
        (tx, req)
    }

    /// gRPC-web is called from browsers, so its responses need the CORS headers
    /// as well.
    #[tokio::test]
    async fn grpc_web_response_carries_cors_headers() {
        let upstream = grpc_echo_upstream().await;
        let mut handler = grpc_handler(upstream, 1024 * 1024);
        handler.middleware_chain = Arc::new([Arc::new(dev_cors())]);

        let call = |origin: &str| {
            Request::post("http://gateway.test/pkg.Echo/Chat")
                .header(http::header::CONTENT_TYPE, "application/grpc-web+proto")
                .header(http::header::ORIGIN, origin)
                .body(Full::new(grpc_frame(b"one")))
                .unwrap()
        };

        let resp = handler.handle(call(ALLOWED_ORIGIN)).await.unwrap();
        assert_eq!(
            header(&resp, http::header::ACCESS_CONTROL_ALLOW_ORIGIN),
            Some(ALLOWED_ORIGIN)
        );
        assert_eq!(
            header(&resp, http::header::ACCESS_CONTROL_ALLOW_CREDENTIALS),
            Some("true")
        );

        let resp = handler.handle(call("https://evil.example")).await.unwrap();
        assert_eq!(
            header(&resp, http::header::ACCESS_CONTROL_ALLOW_ORIGIN),
            None
        );
    }

    /// Next data frame of a response body, within 5 seconds.
    async fn next_data(body: &mut Body) -> Bytes {
        loop {
            let frame = tokio::time::timeout(Duration::from_secs(5), body.frame())
                .await
                .expect("a frame within 5s (is the request body being buffered?)")
                .expect("the stream is still open")
                .expect("no stream error");
            if let Ok(data) = frame.into_data() {
                if !data.is_empty() {
                    return data;
                }
            }
        }
    }

    /// A bidirectional RPC flows message by message: each message reaches the
    /// upstream and its echo comes back before the client sends the next. A
    /// gateway that buffered the request body would wait for the whole
    /// stream and never answer.
    #[tokio::test]
    async fn grpc_bidirectional_stream_flows_message_by_message() {
        let upstream = grpc_echo_upstream().await;
        let handler = grpc_handler(upstream, 1024 * 1024);
        let (tx, req) = grpc_call();

        tx.send(grpc_frame(b"one")).await.unwrap();
        let resp = tokio::time::timeout(Duration::from_secs(5), handler.handle(req))
            .await
            .expect("the response head arrives while the request stream is open")
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let mut body = resp.into_body();
        assert_eq!(next_data(&mut body).await, grpc_frame(b"one"));

        tx.send(grpc_frame(b"two")).await.unwrap();
        assert_eq!(next_data(&mut body).await, grpc_frame(b"two"));
        drop(tx);
    }

    /// `max_body_size` bounds each gRPC message, not the stream: many
    /// messages under the limit pass even though their total is far over it.
    #[tokio::test]
    async fn grpc_limit_applies_per_message_not_per_stream() {
        let upstream = grpc_echo_upstream().await;
        let handler = grpc_handler(upstream, 64);
        let (tx, req) = grpc_call();

        tx.send(grpc_frame(&[b'x'; 32])).await.unwrap();
        let resp = tokio::time::timeout(Duration::from_secs(5), handler.handle(req))
            .await
            .expect("the response head arrives while the request stream is open")
            .unwrap();
        let mut body = resp.into_body();
        let mut echoed = next_data(&mut body).await.len();
        for _ in 0..19 {
            tx.send(grpc_frame(&[b'x'; 32])).await.unwrap();
            echoed += next_data(&mut body).await.len();
        }
        assert_eq!(
            echoed,
            20 * (5 + 32),
            "20 messages, 740 bytes, through a 64-byte limit"
        );
    }

    /// A message declaring a length over the limit is cut off at its prefix
    /// and answered `RESOURCE_EXHAUSTED`, as a gRPC server would.
    #[tokio::test]
    async fn an_oversize_grpc_message_is_resource_exhausted() {
        let upstream = grpc_echo_upstream().await;
        let handler = grpc_handler(upstream, 64);
        let (tx, req) = grpc_call();

        tx.send(grpc_frame(&[b'x'; 1000])).await.unwrap();
        let resp = tokio::time::timeout(Duration::from_secs(5), handler.handle(req))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            resp.headers()
                .get("grpc-status")
                .and_then(|v| v.to_str().ok()),
            Some("8"),
            "RESOURCE_EXHAUSTED"
        );
        drop(tx);
    }

    #[tokio::test]
    async fn probes_answer_on_every_role() {
        let mut handler = create_test_handler();
        let lifecycle = LifecycleState::new(false);
        lifecycle.mark_running();
        handler.set_lifecycle(lifecycle, ProbeRoutes::default());

        for role in [
            ListenerRole::Combined,
            ListenerRole::Public,
            ListenerRole::Private,
        ] {
            handler.set_listener_role(role);
            let resp = handler.handle(get("/livez")).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "{role:?}");
        }
    }

    /// The QUIC listener dispatches through the `H3Handler` trait. Wiring it
    /// to `RequestHandler` is what makes an HTTP/3 request traverse the same
    /// routing, auth and proxy pipeline as an HTTP/2 one.
    #[tokio::test]
    async fn request_handler_serves_the_http3_listener() {
        let handler = create_test_handler();
        let req = Request::builder()
            .method(http::Method::GET)
            .uri("/no-such-route")
            .version(http::Version::HTTP_3)
            .body(Full::new(Bytes::new()))
            .unwrap();

        let resp = octopus_http3::H3Handler::handle(&handler, req)
            .await
            .expect("an h3 request should route like any other");

        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    /// The entry point must accept any `http_body::Body`, not just hyper's
    /// `Incoming`. An HTTP/3 request body is an `h3` stream that can never be
    /// converted into an `Incoming`, so a transport-agnostic `handle` is the
    /// precondition for serving QUIC. Driving it with `Full<Bytes>` proves the
    /// body is buffered and routed like any other.
    #[tokio::test]
    async fn handle_accepts_a_non_hyper_request_body() {
        let handler = create_test_handler();
        let req = Request::builder()
            .method(http::Method::GET)
            .uri("/no-such-route")
            .body(Full::new(Bytes::from_static(b"")))
            .unwrap();

        let resp = handler
            .handle(req)
            .await
            .expect("a non-hyper body should route like any other");

        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    /// The Content-Length check cannot see this request: no such header is
    /// set. Only the streaming cap at the buffering site bounds it, which is
    /// the case that chunked, HTTP/2 and HTTP/3 traffic actually hits.
    #[tokio::test]
    async fn oversize_body_without_content_length_is_rejected() {
        let mut handler = create_test_handler();
        handler.set_request_limits(Some(octopus_middleware::RequestLimits::with_config(
            octopus_middleware::RequestLimitsConfig {
                max_body_size: 16,
                ..Default::default()
            },
        )));

        let req = Request::builder()
            .method(http::Method::POST)
            .uri("/no-such-route")
            .body(Full::new(Bytes::from(vec![b'x'; 4096])))
            .unwrap();
        assert!(
            req.headers().get(http::header::CONTENT_LENGTH).is_none(),
            "test premise: no content-length, so only the streaming cap can catch this"
        );

        let resp = handler
            .handle(req)
            .await
            .expect("limit is a response, not an error");
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    /// A body under the cap must still route normally.
    #[tokio::test]
    async fn body_within_limit_is_routed() {
        let mut handler = create_test_handler();
        handler.set_request_limits(Some(octopus_middleware::RequestLimits::with_config(
            octopus_middleware::RequestLimitsConfig {
                max_body_size: 4096,
                ..Default::default()
            },
        )));

        let req = Request::builder()
            .method(http::Method::POST)
            .uri("/no-such-route")
            .body(Full::new(Bytes::from(vec![b'x'; 16])))
            .unwrap();

        let resp = handler.handle(req).await.unwrap();
        // Reaches routing and 404s, rather than being rejected at the limit.
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    /// With limits unset the previous uncapped behavior is preserved.
    #[tokio::test]
    async fn no_limits_configured_leaves_body_uncapped() {
        let handler = create_test_handler();
        let req = Request::builder()
            .method(http::Method::POST)
            .uri("/no-such-route")
            .body(Full::new(Bytes::from(vec![b'x'; 4096])))
            .unwrap();

        let resp = handler.handle(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[test]
    fn admin_allowlist_empty_allows_all() {
        assert!(admin_ip_allowed(&[], None));
        assert!(admin_ip_allowed(&[], Some("203.0.113.7".parse().unwrap())));
    }

    #[test]
    fn admin_allowlist_matches_cidr_and_denies_others() {
        let allowed = vec![octopus_middleware::IpPattern::parse("10.0.0.0/8").unwrap()];
        assert!(admin_ip_allowed(
            &allowed,
            Some("10.1.2.3".parse().unwrap())
        ));
        assert!(!admin_ip_allowed(
            &allowed,
            Some("192.168.1.1".parse().unwrap())
        ));
        // Unknown client IP is denied when an allowlist is set.
        assert!(!admin_ip_allowed(&allowed, None));
    }

    #[tokio::test]
    async fn sni_check_respects_enforce_flag() {
        let mut handler = create_test_handler();
        // Enforced by default: mismatch rejects, match/no-SNI allowed.
        assert!(handler.should_reject_sni("evil.com", Some("good.com")));
        assert!(!handler.should_reject_sni("good.com", Some("good.com")));
        assert!(!handler.should_reject_sni("anything.com", None));
        // Disabled: never rejects, even on mismatch.
        handler.set_enforce_sni_check(false);
        assert!(!handler.should_reject_sni("evil.com", Some("good.com")));
    }

    #[test]
    fn host_sni_anti_spoof_rules() {
        // No SNI negotiated → cannot compare, allow.
        assert!(RequestHandler::host_matches_sni("foo.acme.com", ""));
        // Host equals SNI → allow.
        assert!(RequestHandler::host_matches_sni(
            "foo.acme.com",
            "foo.acme.com"
        ));
        // Host disagrees with SNI → reject (spoof / coalescing mismatch).
        assert!(!RequestHandler::host_matches_sni(
            "evil.com",
            "foo.acme.com"
        ));
    }

    fn host_of(uri: &str, host_header: Option<&str>) -> String {
        let mut builder = Request::builder().uri(uri);
        if let Some(h) = host_header {
            builder = builder.header("host", h);
        }
        RequestHandler::request_host(&builder.body(()).unwrap())
    }

    #[test]
    fn request_host_is_lowercased_without_port_or_trailing_dot() {
        // The Host header shapes Caddy and ingress controllers send.
        assert_eq!(host_of("/", Some("API.Acme.Dev.:8443")), "api.acme.dev");
        assert_eq!(host_of("/", Some("api.acme.dev")), "api.acme.dev");
        assert_eq!(host_of("/", Some("[::1]:8080")), "[::1]");
        assert_eq!(host_of("/", None), "");
        // An absolute URI (HTTP/2 `:authority`) goes through the same rules.
        assert_eq!(
            host_of("https://API.Acme.Dev.:8443/x", Some("other.dev")),
            "api.acme.dev"
        );
        assert_eq!(host_of("http://[::1]:8080/x", None), "[::1]");
    }

    #[test]
    fn rate_limit_key_is_namespaced_by_gateway() {
        // Two gateways sharing a path get independent buckets; ungated routes
        // keep the bare path (backward compatible).
        assert_eq!(
            RequestHandler::gateway_scoped_rate_limit_key(Some("platform-api"), "/api/users"),
            "platform-api:/api/users"
        );
        assert_eq!(
            RequestHandler::gateway_scoped_rate_limit_key(None, "/api/users"),
            "/api/users"
        );
    }

    #[test]
    fn convention_upstream_builds_service_dns_cluster() {
        let target = ConventionTarget {
            namespace: "acme".into(),
            service: "orders".into(),
            port: 8080,
        };
        // Ungated: registered under the bare Service-DNS key.
        let cluster = RequestHandler::convention_upstream("orders.acme.svc", &target);
        assert_eq!(cluster.name, "orders.acme.svc");
        assert_eq!(cluster.instances.len(), 1);
        assert_eq!(cluster.instances[0].address, "orders.acme.svc");
        assert_eq!(cluster.instances[0].port, 8080);

        // Gateway-scoped: cluster registered under the scoped key, but the
        // instance still targets the real Service DNS address.
        let scoped = RequestHandler::convention_upstream("platform-api:orders.acme.svc", &target);
        assert_eq!(scoped.name, "platform-api:orders.acme.svc");
        assert_eq!(scoped.instances[0].address, "orders.acme.svc");
    }

    #[tokio::test]
    async fn resolve_upstream_passes_through_when_no_convention() {
        let handler = create_test_handler();
        let route = octopus_router::RouteBuilder::new()
            .method(http::Method::GET)
            .path("/x")
            .upstream_name("declared-up")
            .build()
            .unwrap();
        assert_eq!(
            handler
                .resolve_upstream(&route, "anything.com")
                .await
                .unwrap(),
            "declared-up"
        );
    }

    #[tokio::test]
    async fn resolve_upstream_derives_and_registers_convention_upstream() {
        let handler = create_test_handler();
        let conv = octopus_router::Convention {
            base_suffix: ".platform.com".into(),
            roles: vec![
                octopus_router::LabelRole::Service,
                octopus_router::LabelRole::Namespace,
            ],
            default_service: None,
            port: 8080,
            script: None,
            backend: octopus_router::BackendStrategy::default(),
            route_rules: Vec::new(),
        };
        let route = octopus_router::RouteBuilder::new()
            .method(http::Method::GET)
            .path("/*rest")
            .upstream_name("placeholder")
            .host(octopus_router::HostMatch::Wildcard(".platform.com".into()))
            .convention(Some(conv))
            .build()
            .unwrap();

        let key = handler
            .resolve_upstream(&route, "orders.acme.platform.com")
            .await
            .unwrap();
        assert_eq!(key, "orders.acme.svc");
        assert!(
            handler.router.get_upstream("orders.acme.svc").is_some(),
            "convention upstream lazily registered"
        );

        // A host that doesn't fit the convention is rejected.
        assert!(handler
            .resolve_upstream(&route, "platform.com")
            .await
            .is_err());
    }

    #[tokio::test]
    async fn resolve_upstream_with_path_splits_api_and_frontend() {
        use octopus_router::ConventionRouteRule;
        let handler = create_test_handler();
        let conv = octopus_router::Convention {
            base_suffix: ".example.cloud".into(),
            roles: vec![octopus_router::LabelRole::Namespace],
            default_service: Some("studio".into()),
            port: 3000,
            script: None,
            backend: octopus_router::BackendStrategy::default(),
            route_rules: vec![
                ConventionRouteRule {
                    path_prefix: "/api".into(),
                    strip_prefix: true,
                    service_override: Some("api".into()),
                    port_override: Some(7900),
                    add_prefix: None,
                },
                ConventionRouteRule {
                    path_prefix: "/".into(),
                    strip_prefix: false,
                    service_override: Some("studio".into()),
                    port_override: Some(3000),
                    add_prefix: None,
                },
            ],
        };
        let route = octopus_router::RouteBuilder::new()
            .method(http::Method::GET)
            .path("/*rest")
            .upstream_name("placeholder")
            .host(octopus_router::HostMatch::Wildcard(".example.cloud".into()))
            .gateway_id(Some("tenants")) // W4: convention upstream gets gateway-scoped
            .convention(Some(conv))
            .build()
            .unwrap();

        // `/api/*` → the tenant API service on :7900, with `/api` stripped. The
        // upstream key is gateway-scoped ("tenants:...").
        let (key, rewrite) = handler
            .resolve_upstream_with_path(&route, "customer-a.example.cloud", "/api/orders")
            .await
            .unwrap();
        assert_eq!(key, "tenants:api.customer-a.svc");
        assert_eq!(
            rewrite,
            Some(PathRewrite {
                strip: Some("/api".into()),
                add: None
            })
        );
        assert!(handler
            .router
            .get_upstream("tenants:api.customer-a.svc")
            .is_some());

        // Everything else → the tenant frontend on :3000, no rewrite.
        let (key2, rewrite2) = handler
            .resolve_upstream_with_path(&route, "customer-a.example.cloud", "/dashboard")
            .await
            .unwrap();
        assert_eq!(key2, "tenants:studio.customer-a.svc");
        assert_eq!(rewrite2, None);

        // The actual proxied path has `/api` stripped.
        assert_eq!(
            RequestHandler::apply_convention_rewrite("/api/orders".to_string(), &rewrite),
            "/orders"
        );
    }

    #[test]
    fn join_prefix_collapses_replace_prefix_match_slash() {
        // `replacePrefixMatch: "/"` full strip — must NOT become `//public-config`.
        // A Go `net/http` upstream answers `//public-config` with a 301 to the
        // cleaned path, which drops the gateway's external prefix and 404s.
        assert_eq!(super::join_prefix("/", "/public-config"), "/public-config");
        // Exact match of the external prefix strips to empty; root stays `/`.
        assert_eq!(super::join_prefix("/", ""), "/");
        // A real replacement prefix keeps a single seam slash.
        assert_eq!(super::join_prefix("/v2", "/orders"), "/v2/orders");
        assert_eq!(super::join_prefix("/v2", ""), "/v2");
        // A trailing-slash request remainder is preserved.
        assert_eq!(super::join_prefix("/v2", "/"), "/v2/");
        // Empty replacement (pure strip) keeps a single leading slash.
        assert_eq!(super::join_prefix("", "/orders"), "/orders");
    }

    fn convention_route_with_script(script: &str) -> octopus_router::Route {
        let conv = octopus_router::Convention {
            base_suffix: ".platform.com".into(),
            roles: vec![
                octopus_router::LabelRole::Service,
                octopus_router::LabelRole::Namespace,
            ],
            default_service: None,
            port: 8080,
            script: Some(script.into()),
            backend: octopus_router::BackendStrategy::default(),
            route_rules: Vec::new(),
        };
        octopus_router::RouteBuilder::new()
            .method(http::Method::GET)
            .path("/*rest")
            .upstream_name("placeholder")
            .host(octopus_router::HostMatch::Wildcard(".platform.com".into()))
            .convention(Some(conv))
            .build()
            .unwrap()
    }

    #[tokio::test]
    async fn resolve_upstream_rhai_script_overrides_layout() {
        let handler = create_test_handler();
        let route = convention_route_with_script(
            r#"#{ namespace: "override-ns", service: "override-svc" }"#,
        );
        // The script wins over the label layout; port falls back to the convention's.
        let key = handler
            .resolve_upstream(&route, "orders.acme.platform.com")
            .await
            .unwrap();
        assert_eq!(key, "override-svc.override-ns.svc");
        assert!(handler
            .router
            .get_upstream("override-svc.override-ns.svc")
            .is_some());
    }

    #[derive(Debug, Default)]
    struct FakeBackendWatcher {
        calls: std::sync::Mutex<Vec<(String, String, u16, String)>>,
    }
    impl octopus_core::BackendWatcher for FakeBackendWatcher {
        fn ensure(&self, namespace: &str, service: &str, port: u16, key: &str) {
            self.calls
                .lock()
                .unwrap()
                .push((namespace.into(), service.into(), port, key.into()));
        }
    }

    #[tokio::test]
    async fn endpointslice_convention_delegates_to_backend_watcher() {
        let mut handler = create_test_handler();
        let fake = Arc::new(FakeBackendWatcher::default());
        handler.set_backend_watcher(fake.clone());

        let conv = octopus_router::Convention {
            base_suffix: ".platform.com".into(),
            roles: vec![
                octopus_router::LabelRole::Service,
                octopus_router::LabelRole::Namespace,
            ],
            default_service: None,
            port: 8080,
            script: None,
            backend: BackendStrategy::EndpointSlice,
            route_rules: Vec::new(),
        };
        let route = octopus_router::RouteBuilder::new()
            .method(http::Method::GET)
            .path("/*rest")
            .upstream_name("placeholder")
            .host(octopus_router::HostMatch::Wildcard(".platform.com".into()))
            .convention(Some(conv))
            .build()
            .unwrap();

        let key = handler
            .resolve_upstream(&route, "orders.acme.platform.com")
            .await
            .unwrap();
        assert_eq!(key, "orders.acme.svc");

        let calls = fake.calls.lock().unwrap();
        assert_eq!(calls.len(), 1, "EndpointSlice convention calls the watcher");
        assert_eq!(
            calls[0],
            (
                "acme".to_string(),
                "orders".to_string(),
                8080,
                "orders.acme.svc".to_string()
            )
        );
    }

    #[tokio::test]
    async fn resolve_cache_reuses_derivation_for_same_host() {
        let handler = create_test_handler();
        // uuid() yields a fresh value every derivation, so identical keys across
        // two resolves of the same host prove the derivation was cached.
        let route = convention_route_with_script(r#"#{ namespace: "ns", service: uuid() }"#);

        let k1 = handler
            .resolve_upstream(&route, "foo.platform.com")
            .await
            .unwrap();
        let k2 = handler
            .resolve_upstream(&route, "foo.platform.com")
            .await
            .unwrap();
        assert_eq!(
            k1, k2,
            "second resolve served from cache (uuid not regenerated)"
        );

        // A different host derives fresh.
        let k3 = handler
            .resolve_upstream(&route, "bar.platform.com")
            .await
            .unwrap();
        assert_ne!(k1, k3, "distinct hosts derive independently");
    }

    #[tokio::test]
    async fn resolve_upstream_rhai_decline_falls_back_to_layout() {
        let handler = create_test_handler();
        // Script declines (returns unit) → label layout is used.
        let route = convention_route_with_script("()");
        let key = handler
            .resolve_upstream(&route, "orders.acme.platform.com")
            .await
            .unwrap();
        assert_eq!(key, "orders.acme.svc");
    }

    #[test]
    fn rewrites_location_for_proxy_route() {
        use http::HeaderMap;
        use octopus_router::{PathMode, ProxySpec};
        let route = octopus_router::RouteBuilder::new()
            .method(http::Method::GET)
            .path("/example")
            .upstream_name("u")
            .strip_prefix("/example")
            .proxy(Some(ProxySpec {
                origin: None,
                path_mode: PathMode::Strip,
                rewrite_redirects: true,
                rewrite_cookie_path: false,
            }))
            .build()
            .unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(http::header::LOCATION, "/public-config".parse().unwrap());
        RequestHandler::apply_redirect_rewrite(
            &route,
            "gw.example.cloud",
            Some("10.0.0.1:7900"),
            &mut headers,
        );
        assert_eq!(
            headers.get(http::header::LOCATION).unwrap(),
            "/example/public-config"
        );
    }

    #[test]
    fn does_not_rewrite_when_flag_off() {
        use http::HeaderMap;
        let route = octopus_router::RouteBuilder::new()
            .method(http::Method::GET)
            .path("/example")
            .upstream_name("u")
            .strip_prefix("/example")
            .build()
            .unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(http::header::LOCATION, "/public-config".parse().unwrap());
        RequestHandler::apply_redirect_rewrite(
            &route,
            "gw.example.cloud",
            Some("10.0.0.1:7900"),
            &mut headers,
        );
        // No proxy spec → no rewrite.
        assert_eq!(
            headers.get(http::header::LOCATION).unwrap(),
            "/public-config"
        );
    }

    #[test]
    fn passthrough_keeps_full_path() {
        use octopus_router::{PathMode, ProxySpec};
        let route = octopus_router::RouteBuilder::new()
            .method(http::Method::GET)
            .path("/example")
            .upstream_name("u")
            .strip_prefix("/example")
            .proxy(Some(ProxySpec {
                origin: None,
                path_mode: PathMode::Passthrough,
                rewrite_redirects: true,
                rewrite_cookie_path: false,
            }))
            .build()
            .unwrap();
        let out = RequestHandler::compute_upstream_path(&route, "/example/public-config", &None);
        assert_eq!(out, "/example/public-config");
    }

    #[test]
    fn strip_mode_strips_prefix() {
        let route = octopus_router::RouteBuilder::new()
            .method(http::Method::GET)
            .path("/example")
            .upstream_name("u")
            .strip_prefix("/example")
            .build()
            .unwrap();
        let out = RequestHandler::compute_upstream_path(&route, "/example/public-config", &None);
        assert_eq!(out, "/public-config");
    }

    #[test]
    fn set_cookie_non_utf8_preserved() {
        use http::header::SET_COOKIE;
        use http::HeaderMap;
        use octopus_router::{PathMode, ProxySpec};

        let route = octopus_router::RouteBuilder::new()
            .method(http::Method::GET)
            .path("/example")
            .upstream_name("u")
            .strip_prefix("/example")
            .proxy(Some(ProxySpec {
                origin: None,
                path_mode: PathMode::Strip,
                rewrite_redirects: true,
                rewrite_cookie_path: true,
            }))
            .build()
            .unwrap();

        let mut headers = HeaderMap::new();
        // Non-UTF-8 cookie — HeaderValue::from_bytes allows arbitrary bytes.
        headers.append(
            SET_COOKIE,
            http::HeaderValue::from_bytes(b"sid=\xff\xfe; Path=/").unwrap(),
        );
        // Normal UTF-8 cookie whose Path= should be rewritten.
        headers.append(SET_COOKIE, http::HeaderValue::from_static("a=b; Path=/"));

        RequestHandler::apply_redirect_rewrite(
            &route,
            "gw.example.cloud",
            Some("10.0.0.1:7900"),
            &mut headers,
        );

        let cookies: Vec<&http::HeaderValue> = headers.get_all(SET_COOKIE).iter().collect();
        // (a) Both cookies must still be present.
        assert_eq!(cookies.len(), 2, "both cookies preserved");
        // (b) Non-UTF-8 bytes are unchanged.
        assert!(
            headers
                .get_all(SET_COOKIE)
                .iter()
                .any(|v| v.as_bytes() == b"sid=\xff\xfe; Path=/"),
            "non-UTF-8 cookie bytes unchanged"
        );
        // (c) Normal cookie Path= gets the external prefix prepended.
        assert!(
            headers
                .get_all(SET_COOKIE)
                .iter()
                .any(|v| v.as_bytes() == b"a=b; Path=/example/"),
            "normal cookie path rewritten"
        );
    }

    #[test]
    fn proxy_some_but_flags_off_does_not_rewrite() {
        use http::HeaderMap;
        use octopus_router::{PathMode, ProxySpec};

        let route = octopus_router::RouteBuilder::new()
            .method(http::Method::GET)
            .path("/example")
            .upstream_name("u")
            .strip_prefix("/example")
            .proxy(Some(ProxySpec {
                origin: None,
                path_mode: PathMode::Strip,
                rewrite_redirects: false,
                rewrite_cookie_path: false,
            }))
            .build()
            .unwrap();

        let mut headers = HeaderMap::new();
        headers.insert(http::header::LOCATION, "/public-config".parse().unwrap());

        RequestHandler::apply_redirect_rewrite(
            &route,
            "gw.example.cloud",
            Some("10.0.0.1:7900"),
            &mut headers,
        );

        // Both flags are off → Location must be unchanged.
        assert_eq!(
            headers.get(http::header::LOCATION).unwrap(),
            "/public-config",
            "Location unchanged when both proxy flags are off"
        );
    }

    #[test]
    fn origin_route_produces_origin_upstream_key() {
        use octopus_router::{PathMode, ProxySpec, Scheme, UpstreamOrigin};
        let route = octopus_router::RouteBuilder::new()
            .method(http::Method::GET)
            .path("/ext")
            .upstream_name("u")
            .proxy(Some(ProxySpec {
                origin: Some(UpstreamOrigin {
                    scheme: Scheme::Https,
                    host: "api.example.com".into(),
                    port: 443,
                    sni: None,
                    tls_verify: true,
                }),
                path_mode: PathMode::Strip,
                rewrite_redirects: true,
                rewrite_cookie_path: false,
            }))
            .build()
            .unwrap();
        assert_eq!(
            RequestHandler::origin_upstream_key(&route).as_deref(),
            Some("__origin__:api.example.com:443")
        );
    }

    #[test]
    fn no_origin_returns_none_for_origin_upstream_key() {
        use octopus_router::{PathMode, ProxySpec};
        // Route without proxy.origin → None.
        let route_no_proxy = octopus_router::RouteBuilder::new()
            .method(http::Method::GET)
            .path("/ext")
            .upstream_name("u")
            .build()
            .unwrap();
        assert_eq!(RequestHandler::origin_upstream_key(&route_no_proxy), None);

        // Route with proxy but origin == None → None.
        let route_no_origin = octopus_router::RouteBuilder::new()
            .method(http::Method::GET)
            .path("/ext")
            .upstream_name("u")
            .proxy(Some(ProxySpec {
                origin: None,
                path_mode: PathMode::Strip,
                rewrite_redirects: false,
                rewrite_cookie_path: false,
            }))
            .build()
            .unwrap();
        assert_eq!(RequestHandler::origin_upstream_key(&route_no_origin), None);
    }

    #[test]
    fn origin_key_format_is_stable() {
        use octopus_router::{Scheme, UpstreamOrigin};
        // Http scheme: key must encode host and port; scheme is not part of the key.
        let http_origin = UpstreamOrigin {
            scheme: Scheme::Http,
            host: "example.com".into(),
            port: 80,
            sni: None,
            tls_verify: true,
        };
        assert_eq!(
            RequestHandler::origin_upstream_key(
                &octopus_router::RouteBuilder::new()
                    .method(http::Method::GET)
                    .path("/ext")
                    .upstream_name("u")
                    .proxy(Some(octopus_router::ProxySpec {
                        origin: Some(http_origin),
                        path_mode: octopus_router::PathMode::Strip,
                        rewrite_redirects: false,
                        rewrite_cookie_path: false,
                    }))
                    .build()
                    .unwrap()
            )
            .as_deref(),
            Some("__origin__:example.com:80")
        );
    }

    #[tokio::test]
    async fn origin_route_short_circuits_resolve_upstream_with_path() {
        use octopus_router::{PathMode, ProxySpec, Scheme, UpstreamOrigin};
        let handler = create_test_handler();
        let route = octopus_router::RouteBuilder::new()
            .method(http::Method::GET)
            .path("/ext")
            .upstream_name("u")
            .proxy(Some(ProxySpec {
                origin: Some(UpstreamOrigin {
                    scheme: Scheme::Https,
                    host: "api.example.com".into(),
                    port: 443,
                    sni: None,
                    tls_verify: true,
                }),
                path_mode: PathMode::Strip,
                rewrite_redirects: true,
                rewrite_cookie_path: false,
            }))
            .build()
            .unwrap();

        let (key, rewrite) = handler
            .resolve_upstream_with_path(&route, "any.host.com", "/ext/path")
            .await
            .unwrap();
        assert_eq!(key, "__origin__:api.example.com:443");
        assert!(rewrite.is_none(), "origin routes carry no path rewrite");
        // The synthetic upstream must be registered in the router.
        assert!(
            handler
                .router
                .get_upstream("__origin__:api.example.com:443")
                .is_some(),
            "synthetic origin upstream registered"
        );
    }

    // ── Request body streaming ─────────────────────────────────────────────

    /// What [`ResponseSpy`] does with the chain's response.
    #[derive(Debug, Clone, Copy)]
    enum SpyMode {
        /// Return the response it gets back.
        PassThrough,
        /// Ignore it and return a response of its own.
        Replace,
        /// Call `next` twice and return the second response.
        CallTwice,
        /// Call `next` twice and return the first response.
        ReturnFirstOfTwo,
    }

    /// Records the response body size it sees and handles the response as
    /// its [`SpyMode`] says.
    #[derive(Debug)]
    struct ResponseSpy {
        needs_body: bool,
        mode: SpyMode,
        seen: Arc<std::sync::Mutex<Vec<usize>>>,
    }

    impl ResponseSpy {
        fn with_log(
            needs_body: bool,
            mode: SpyMode,
        ) -> (Arc<dyn Middleware>, Arc<std::sync::Mutex<Vec<usize>>>) {
            let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
            let spy: Arc<dyn Middleware> = Arc::new(Self {
                needs_body,
                mode,
                seen: Arc::clone(&seen),
            });
            (spy, seen)
        }
    }

    #[async_trait::async_trait]
    impl Middleware for ResponseSpy {
        fn needs_request_body(&self, _parts: &http::request::Parts) -> bool {
            false
        }

        fn needs_response_body(
            &self,
            _req: &http::request::Parts,
            _resp: &http::response::Parts,
        ) -> bool {
            self.needs_body
        }

        async fn call(
            &self,
            req: Request<octopus_core::middleware::Body>,
            next: octopus_core::middleware::Next,
        ) -> Result<Response<octopus_core::middleware::Body>> {
            let record = |resp: &Response<octopus_core::middleware::Body>| {
                let len = http_body::Body::size_hint(resp.body()).exact().unwrap_or(0);
                self.seen.lock().unwrap().push(len as usize);
            };
            match self.mode {
                SpyMode::PassThrough => {
                    let resp = next.run(req).await?;
                    record(&resp);
                    Ok(resp)
                }
                SpyMode::Replace => {
                    let resp = next.run(req).await?;
                    record(&resp);
                    Ok(Response::builder()
                        .status(StatusCode::IM_A_TEAPOT)
                        .body(Full::new(Bytes::from_static(b"teapot")))
                        .unwrap())
                }
                SpyMode::CallTwice | SpyMode::ReturnFirstOfTwo => {
                    let (parts, body) = req.into_parts();
                    let first = next
                        .clone()
                        .run(Request::from_parts(parts.clone(), body.clone()))
                        .await?;
                    let second = next.run(Request::from_parts(parts, body)).await?;
                    record(&first);
                    record(&second);
                    Ok(if matches!(self.mode, SpyMode::CallTwice) {
                        second
                    } else {
                        first
                    })
                }
            }
        }
    }

    const DOWNLOAD_LEN: usize = 64 * 1024;

    async fn download_upstream() -> wiremock::MockServer {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_raw(vec![b'd'; DOWNLOAD_LEN], "application/octet-stream"),
            )
            .mount(&server)
            .await;
        server
    }

    /// A handler with one `GET /download` route to `upstream` and `chain`.
    fn download_handler(
        upstream: std::net::SocketAddr,
        chain: Vec<Arc<dyn Middleware>>,
    ) -> RequestHandler {
        let router = Arc::new(Router::new());
        let mut cluster = UpstreamCluster::new("up");
        cluster.add_instance(UpstreamInstance::new(
            "u1",
            upstream.ip().to_string(),
            upstream.port(),
        ));
        router.register_upstream(cluster);
        router
            .add_route(
                octopus_router::RouteBuilder::new()
                    .method(http::Method::GET)
                    .path("/download")
                    .upstream_name("up")
                    .build()
                    .unwrap(),
            )
            .unwrap();
        let client = HttpClient::with_timeout(Duration::from_secs(30));
        let proxy = Arc::new(HttpProxy::new(client, ProxyConfig::default()));
        RequestHandler::with_middleware(
            router,
            proxy,
            Arc::new(AtomicUsize::new(0)),
            Arc::from(chain),
        )
    }

    fn download_request() -> Request<Full<Bytes>> {
        Request::builder()
            .uri("http://gateway.test/download")
            .body(Full::new(Bytes::new()))
            .unwrap()
    }

    /// Whether the response body comes straight from the upstream, and its
    /// bytes.
    async fn read_response(resp: Response<Body>) -> (bool, Bytes) {
        let streamed = matches!(
            resp.body(),
            Either::Right(StreamedBody {
                source: BodySource::Upstream(_),
                ..
            })
        );
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (streamed, bytes)
    }

    #[tokio::test]
    async fn response_streams_when_no_middleware_needs_the_body() {
        let upstream = download_upstream().await;
        let (spy, seen) = ResponseSpy::with_log(false, SpyMode::PassThrough);
        let handler = download_handler(*upstream.address(), vec![spy]);

        let resp = handler.handle(download_request()).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let (streamed, bytes) = read_response(resp).await;
        assert!(streamed);
        assert_eq!(bytes.len(), DOWNLOAD_LEN);
        assert_eq!(
            *seen.lock().unwrap(),
            vec![0],
            "middleware saw the placeholder"
        );
    }

    #[tokio::test]
    async fn response_streams_without_a_middleware_chain() {
        let upstream = download_upstream().await;
        let handler = download_handler(*upstream.address(), vec![]);

        let (streamed, bytes) =
            read_response(handler.handle(download_request()).await.unwrap()).await;
        assert!(streamed);
        assert_eq!(bytes.len(), DOWNLOAD_LEN);
    }

    #[tokio::test]
    async fn response_is_buffered_when_a_middleware_needs_the_body() {
        let upstream = download_upstream().await;
        let (spy, seen) = ResponseSpy::with_log(true, SpyMode::PassThrough);
        let handler = download_handler(*upstream.address(), vec![spy]);

        let (streamed, bytes) =
            read_response(handler.handle(download_request()).await.unwrap()).await;
        assert!(!streamed);
        assert_eq!(bytes.len(), DOWNLOAD_LEN);
        assert_eq!(*seen.lock().unwrap(), vec![DOWNLOAD_LEN]);
    }

    #[tokio::test]
    async fn response_streaming_can_be_turned_off() {
        let upstream = download_upstream().await;
        let mut handler = download_handler(*upstream.address(), vec![]);
        handler.set_response_streaming(false);

        let (streamed, bytes) =
            read_response(handler.handle(download_request()).await.unwrap()).await;
        assert!(!streamed);
        assert_eq!(bytes.len(), DOWNLOAD_LEN);
    }

    /// A middleware that returns a response of its own replaces the upstream
    /// one entirely; the parked upstream body is dropped.
    #[tokio::test]
    async fn a_replaced_response_drops_the_streamed_body() {
        let upstream = download_upstream().await;
        let (spy, _) = ResponseSpy::with_log(false, SpyMode::Replace);
        let handler = download_handler(*upstream.address(), vec![spy]);

        let resp = handler.handle(download_request()).await.unwrap();
        assert_eq!(resp.status(), StatusCode::IM_A_TEAPOT);
        let (streamed, bytes) = read_response(resp).await;
        assert!(!streamed);
        assert_eq!(&bytes[..], b"teapot");
    }

    /// A middleware that calls `next` again (to retry) gets the last attempt's
    /// body streamed.
    #[tokio::test]
    async fn calling_next_twice_streams_the_last_attempt() {
        let upstream = download_upstream().await;
        let (spy, seen) = ResponseSpy::with_log(false, SpyMode::CallTwice);
        let handler = download_handler(*upstream.address(), vec![spy]);

        let resp = handler.handle(download_request()).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let (streamed, bytes) = read_response(resp).await;
        assert!(streamed);
        assert_eq!(bytes.len(), DOWNLOAD_LEN);
        assert_eq!(*seen.lock().unwrap(), vec![0, 0]);
        assert_eq!(upstream.received_requests().await.unwrap().len(), 2);
    }

    /// Returning an earlier attempt's placeholder, whose body was replaced by
    /// a later attempt's, cannot be completed: a 502, not an empty 200.
    #[tokio::test]
    async fn returning_an_earlier_attempt_is_a_bad_gateway() {
        let upstream = download_upstream().await;
        let (spy, _) = ResponseSpy::with_log(false, SpyMode::ReturnFirstOfTwo);
        let handler = download_handler(*upstream.address(), vec![spy]);

        let resp = handler.handle(download_request()).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
    }

    /// Records the body size each request reached it with.
    #[derive(Debug)]
    struct BodySpy {
        needs_body: bool,
        seen: Arc<std::sync::Mutex<Vec<usize>>>,
    }

    #[async_trait::async_trait]
    impl Middleware for BodySpy {
        fn needs_request_body(&self, _parts: &http::request::Parts) -> bool {
            self.needs_body
        }

        async fn call(
            &self,
            req: Request<octopus_core::middleware::Body>,
            next: octopus_core::middleware::Next,
        ) -> Result<Response<octopus_core::middleware::Body>> {
            let len = http_body::Body::size_hint(req.body()).exact().unwrap_or(0);
            self.seen.lock().unwrap().push(len as usize);
            next.run(req).await
        }
    }

    /// The Host must match the TLS server name whatever the request asks for,
    /// and a mismatch is refused before the chain or the upstream sees it.
    #[tokio::test]
    async fn the_host_check_covers_every_exchange_kind() {
        // Nothing listens here: reaching the upstream would be a 502.
        let mut handler = grpc_handler(([127, 0, 0, 1], 1).into(), 1024);
        let seen = Arc::default();
        handler.middleware_chain = Arc::new([Arc::new(BodySpy {
            needs_body: false,
            seen: Arc::clone(&seen),
        })]);
        let kinds: [(http::Method, &[(&str, &str)]); 4] = [
            (http::Method::GET, &[]),
            (
                http::Method::GET,
                &[("connection", "upgrade"), ("upgrade", "websocket")],
            ),
            (http::Method::GET, &[("accept", "text/event-stream")]),
            (http::Method::POST, &[("content-type", "application/grpc")]),
        ];
        for (method, headers) in kinds {
            let mut req = Request::builder()
                .method(method)
                .uri("http://evil.test/pkg.Echo/Chat")
                .extension(octopus_tls::TlsSniName(Some("good.test".to_string())));
            for (name, value) in headers {
                req = req.header(*name, *value);
            }
            let resp = handler
                .handle(req.body(Full::new(Bytes::new())).unwrap())
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::MISDIRECTED_REQUEST,
                "{headers:?}"
            );
        }
        assert!(seen.lock().unwrap().is_empty());
    }

    /// Middleware that inspects request bodies (the WAF, say) sees the body
    /// of an SSE or gRPC request too, so the headers that select those paths
    /// do not hide a body from it.
    #[tokio::test]
    async fn body_inspecting_middleware_sees_sse_and_grpc_bodies() {
        let seen = Arc::default();
        let spy = Arc::new(BodySpy {
            needs_body: true,
            seen: Arc::clone(&seen),
        });

        let (mut handler, _upstream) = sse_cors_handler(None).await;
        handler.middleware_chain = Arc::new([Arc::clone(&spy) as Arc<dyn Middleware>]);
        let req = sse_from(ALLOWED_ORIGIN);
        let sent = http_body::Body::size_hint(req.body()).exact().unwrap() as usize;
        assert_eq!(handler.handle(req).await.unwrap().status(), StatusCode::OK);
        assert_eq!(*seen.lock().unwrap(), [sent]);

        // The buffered call still reaches the upstream whole.
        let mut handler = grpc_handler(grpc_echo_upstream().await, 64);
        handler.middleware_chain = Arc::new([spy]);
        let call = |payload: &[u8]| {
            Request::post("http://gateway.test/pkg.Echo/Chat")
                .header(http::header::CONTENT_TYPE, "application/grpc")
                .body(Full::new(grpc_frame(payload)))
                .unwrap()
        };
        let resp = handler.handle(call(b"one")).await.unwrap();
        let mut body = resp.into_body();
        assert_eq!(next_data(&mut body).await, grpc_frame(b"one"));
        assert_eq!(seen.lock().unwrap().last(), Some(&grpc_frame(b"one").len()));

        // It is held in memory, so it is limited like any buffered body.
        let resp = handler.handle(call(&[b'x'; 100])).await.unwrap();
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    /// Middleware that stores or compresses response bodies leaves an event
    /// stream alone: each client gets the upstream's stream, never an empty
    /// or stored copy.
    #[tokio::test]
    async fn an_event_stream_is_not_stored_or_compressed() {
        let upstream = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::path("/events"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .insert_header("cache-control", "max-age=60")
                    .set_body_raw("data: hi\n\n", "text/event-stream; charset=utf-8"),
            )
            .mount(&upstream)
            .await;
        let handler = create_test_handler();
        let mut cluster = UpstreamCluster::new("up");
        cluster.add_instance(UpstreamInstance::new(
            "u1",
            upstream.address().ip().to_string(),
            upstream.address().port(),
        ));
        handler.router.register_upstream(cluster);
        for method in [http::Method::GET, http::Method::POST] {
            handler
                .router
                .add_route(
                    octopus_router::RouteBuilder::new()
                        .method(method)
                        .path("/events")
                        .upstream_name("up")
                        .build()
                        .unwrap(),
                )
                .unwrap();
        }
        let chains: [Vec<Arc<dyn Middleware>>; 4] = [
            vec![Arc::new(octopus_middleware::Caching::new())],
            vec![Arc::new(octopus_middleware::Deduplication::new())],
            vec![Arc::new(octopus_middleware::Compression::new())],
            vec![Arc::new(octopus_compression::CompressionMiddleware::new(
                octopus_compression::CompressionConfig::default(),
            ))],
        ];
        for chain in chains {
            let mut handler = handler.clone();
            handler.middleware_chain = Arc::from(chain);
            for method in [http::Method::GET, http::Method::POST] {
                for attempt in 0..2 {
                    let req = Request::builder()
                        .method(method.clone())
                        .uri("http://gateway.test/events")
                        .header(http::header::ACCEPT, "text/event-stream")
                        .header(http::header::ACCEPT_ENCODING, "gzip, br")
                        .header("idempotency-key", "k1")
                        .body(Full::new(Bytes::new()))
                        .unwrap();
                    let resp = handler.handle(req).await.unwrap();
                    let context = format!("{method} {attempt} {:?}", handler.middleware_chain);
                    assert!(
                        header(&resp, http::header::CONTENT_ENCODING).is_none(),
                        "{context}"
                    );
                    assert_eq!(
                        header(&resp, http::header::CONTENT_LENGTH),
                        Some("10"),
                        "the upstream's own length: {context}"
                    );
                    let body = resp.into_body().collect().await.unwrap().to_bytes();
                    assert_eq!(body, "data: hi\n\n", "{context}");
                }
            }
        }
        assert_eq!(upstream.received_requests().await.unwrap().len(), 16);
    }

    /// A handler with one `POST /upload` route to `upstream` and `chain`.
    fn upload_handler(
        upstream: std::net::SocketAddr,
        chain: Vec<Arc<dyn Middleware>>,
        buffer_route: bool,
    ) -> RequestHandler {
        let router = Arc::new(Router::new());
        let mut cluster = UpstreamCluster::new("up");
        cluster.add_instance(UpstreamInstance::new(
            "u1",
            upstream.ip().to_string(),
            upstream.port(),
        ));
        router.register_upstream(cluster);
        router
            .add_route(
                octopus_router::RouteBuilder::new()
                    .method(http::Method::POST)
                    .path("/upload")
                    .upstream_name("up")
                    .buffer_request_body(buffer_route)
                    .build()
                    .unwrap(),
            )
            .unwrap();
        let client = HttpClient::with_timeout(Duration::from_secs(30));
        let proxy = Arc::new(HttpProxy::new(client, ProxyConfig::default()));
        let mut handler = RequestHandler::with_middleware(
            router,
            proxy,
            Arc::new(AtomicUsize::new(0)),
            Arc::from(chain),
        );
        handler.set_body_streaming(true, 1024);
        handler
    }

    fn upload(len: usize) -> Request<Full<Bytes>> {
        Request::builder()
            .method(http::Method::POST)
            .uri("http://gateway.test/upload")
            .body(Full::new(Bytes::from(vec![b'u'; len])))
            .unwrap()
    }

    async fn upload_upstream() -> wiremock::MockServer {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(wiremock::ResponseTemplate::new(200))
            .mount(&server)
            .await;
        server
    }

    async fn received_body_lens(server: &wiremock::MockServer) -> Vec<usize> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| r.body.len())
            .collect()
    }

    /// A middleware that never reads the body lets a large one stream: it
    /// sees the empty placeholder, and the upstream still gets every byte.
    #[tokio::test]
    async fn streamed_body_bypasses_middleware_that_does_not_need_it() {
        let upstream = upload_upstream().await;
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let spy: Arc<dyn Middleware> = Arc::new(BodySpy {
            needs_body: false,
            seen: Arc::clone(&seen),
        });
        let handler = upload_handler(*upstream.address(), vec![spy], false);

        let resp = handler.handle(upload(64 * 1024)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            *seen.lock().unwrap(),
            vec![0],
            "middleware saw the placeholder"
        );
        assert_eq!(received_body_lens(&upstream).await, vec![64 * 1024]);
    }

    /// A middleware that needs the body gets it buffered, however large.
    #[tokio::test]
    async fn middleware_that_needs_the_body_gets_it_buffered() {
        let upstream = upload_upstream().await;
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let spy: Arc<dyn Middleware> = Arc::new(BodySpy {
            needs_body: true,
            seen: Arc::clone(&seen),
        });
        let handler = upload_handler(*upstream.address(), vec![spy], false);

        let resp = handler.handle(upload(64 * 1024)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(*seen.lock().unwrap(), vec![64 * 1024]);
        assert_eq!(received_body_lens(&upstream).await, vec![64 * 1024]);
    }

    /// Middleware written before streaming (no `needs_request_body`) keeps
    /// seeing the body: the trait default is to buffer.
    #[tokio::test]
    async fn middleware_default_is_to_buffer() {
        #[derive(Debug)]
        struct Legacy(Arc<std::sync::Mutex<Vec<usize>>>);

        #[async_trait::async_trait]
        impl Middleware for Legacy {
            async fn call(
                &self,
                req: Request<octopus_core::middleware::Body>,
                next: octopus_core::middleware::Next,
            ) -> Result<Response<octopus_core::middleware::Body>> {
                let len = http_body::Body::size_hint(req.body()).exact().unwrap_or(0);
                self.0.lock().unwrap().push(len as usize);
                next.run(req).await
            }
        }

        let upstream = upload_upstream().await;
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let legacy: Arc<dyn Middleware> = Arc::new(Legacy(Arc::clone(&seen)));
        let handler = upload_handler(*upstream.address(), vec![legacy], false);

        let resp = handler.handle(upload(8 * 1024)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(*seen.lock().unwrap(), vec![8 * 1024]);
    }

    /// A middleware that calls `next` twice on a streamed request gets an
    /// error the second time instead of silently sending an empty body.
    #[tokio::test]
    async fn streamed_body_cannot_be_replayed_by_middleware() {
        #[derive(Debug)]
        struct Twice;

        #[async_trait::async_trait]
        impl Middleware for Twice {
            fn needs_request_body(&self, _parts: &http::request::Parts) -> bool {
                false // wrong on purpose: it does replay
            }

            async fn call(
                &self,
                req: Request<octopus_core::middleware::Body>,
                next: octopus_core::middleware::Next,
            ) -> Result<Response<octopus_core::middleware::Body>> {
                let first = next.clone().run(req.clone()).await?;
                assert_eq!(first.status(), StatusCode::OK);
                next.run(req).await
            }
        }

        let upstream = upload_upstream().await;
        let handler = upload_handler(*upstream.address(), vec![Arc::new(Twice)], false);
        let err = handler.handle(upload(8 * 1024)).await.unwrap_err();
        assert!(err.to_string().contains("cannot be replayed"), "{err}");
        assert_eq!(received_body_lens(&upstream).await, vec![8 * 1024]);
    }

    /// The buffer-or-stream decision.
    #[tokio::test]
    async fn should_stream_body_rules() {
        let upstream = upload_upstream().await;
        let mut handler = upload_handler(*upstream.address(), Vec::new(), false);
        let decide = |h: &RequestHandler, req: Request<Full<Bytes>>| {
            let path = req.uri().path().to_string();
            let (parts, body) = req.into_parts();
            h.should_stream_body(&parts, &body, &path)
        };

        assert!(!decide(&handler, upload(0)), "empty body");
        assert!(!decide(&handler, upload(1024)), "at the buffer size");
        assert!(decide(&handler, upload(1025)), "over the buffer size");

        // A body declaring trailers streams whatever its size: buffering
        // would drop them.
        let mut with_trailers = upload(16);
        with_trailers.headers_mut().insert(
            http::header::TRAILER,
            http::HeaderValue::from_static("x-checksum"),
        );
        assert!(decide(&handler, with_trailers), "declares trailers");

        // Unknown length streams.
        let (parts, _) = upload(0).into_parts();
        let unknown = http_body_util::StreamBody::new(futures::stream::iter(vec![Ok::<
            _,
            std::convert::Infallible,
        >(
            http_body::Frame::data(Bytes::from_static(b"x")),
        )]));
        assert!(handler.should_stream_body(&parts, &unknown, "/upload"));

        // FARP endpoints read the body in memory.
        let farp = farp_test_handler();
        let mut farp_req = upload(4096);
        *farp_req.uri_mut() = "/_farp/v1/register".parse().unwrap();
        let mut farp = farp;
        farp.set_body_streaming(true, 1024);
        assert!(!decide(&farp, farp_req));

        // Off switch.
        handler.set_body_streaming(false, 1024);
        assert!(!decide(&handler, upload(1 << 20)));
    }

    /// `buffer_request_body` on a route forces buffering (and so retries).
    #[tokio::test]
    async fn route_buffer_request_body_forces_buffering() {
        let upstream = upload_upstream().await;
        let handler = upload_handler(*upstream.address(), Vec::new(), true);
        let (parts, body) = upload(64 * 1024).into_parts();
        assert!(!handler.should_stream_body(&parts, &body, "/upload"));
    }
}
