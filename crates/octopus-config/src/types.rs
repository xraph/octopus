//! Configuration types

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::time::Duration;

/// Main configuration
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Config {
    /// Gateway configuration
    pub gateway: GatewayConfig,

    /// Upstream services
    #[serde(default)]
    pub upstreams: Vec<UpstreamConfig>,

    /// Routes
    #[serde(default)]
    pub routes: Vec<RouteConfig>,

    /// Plugins
    #[serde(default)]
    pub plugins: Vec<PluginConfig>,

    /// FARP (service discovery and auto-routing)
    #[serde(default)]
    pub farp: FarpConfig,

    /// Observability
    #[serde(default)]
    pub observability: ObservabilityConfig,

    /// Named authentication providers
    #[serde(default)]
    pub auth_providers: HashMap<String, AuthProviderConfig>,

    /// Global authentication and authorization settings
    #[serde(default)]
    pub auth: AuthConfig,

    /// Global CORS configuration
    #[serde(default)]
    pub cors: Option<CorsGlobalConfig>,

    /// Admin dashboard configuration
    #[serde(default)]
    pub admin: AdminConfig,

    /// gRPC gateway configuration
    #[serde(default)]
    pub grpc: GrpcConfig,

    /// GraphQL gateway configuration
    #[serde(default)]
    pub graphql: GraphQLConfig,

    /// Kubernetes operator (Gateway API + Octopus CRDs)
    #[serde(default)]
    pub kubernetes: KubernetesConfig,
}

/// Kubernetes operator configuration.
///
/// When `enabled`, the gateway runs an in-process controller that programs the
/// router from the Kubernetes Gateway API and Octopus CRDs.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct KubernetesConfig {
    /// Run the in-process Kubernetes controller.
    pub enabled: bool,

    /// GatewayClass name this instance reconciles
    /// (controllerName `gateway.octopus.io/gateway-controller`).
    pub gateway_class: String,

    /// Namespaces to watch (empty = all namespaces).
    pub watch_namespaces: Vec<String>,

    /// Use leader election (a `coordination.k8s.io/v1` Lease) so only one
    /// replica writes resource status when scaled out.
    pub leader_election: bool,

    /// Terminate TLS on the gateway listener using certificates from HTTPS
    /// Gateway listeners' `tls.certificateRefs` Secrets (hot-reloaded). Opt-in;
    /// ignored when static `gateway.tls` is configured. When enabled the listen
    /// port serves HTTPS (SNI), not plain HTTP.
    pub terminate_tls: bool,

    /// Container image used to render `Dedicated` virtual-gateway deployments.
    /// When unset, `OctopusGateway`s with `isolation: dedicated` are NOT rendered
    /// into their own workloads (they fall back to shared-edge behavior).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dedicated_gateway_image: Option<String>,

    /// Marks this instance as the dedicated child for the named gateway: it serves
    /// ONLY that gateway's routes. Set automatically in rendered `Dedicated`
    /// children; leave unset for the edge. When set, this instance does NOT render
    /// further dedicated children.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serve_only_gateway: Option<String>,
}

impl Default for KubernetesConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            gateway_class: "octopus".to_string(),
            watch_namespaces: Vec::new(),
            leader_election: true,
            terminate_tls: false,
            dedicated_gateway_image: None,
            serve_only_gateway: None,
        }
    }
}

/// Gateway configuration
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct GatewayConfig {
    /// Listen address
    pub listen: SocketAddr,

    /// Worker threads (0 = auto)
    #[serde(default)]
    pub workers: usize,

    /// Request timeout
    #[serde(default = "default_timeout", with = "humantime_serde")]
    pub request_timeout: Duration,

    /// Graceful shutdown timeout (wait for in-flight requests)
    #[serde(default = "default_shutdown_timeout", with = "humantime_serde")]
    pub shutdown_timeout: Duration,

    /// Delay after SIGTERM before the server stops accepting connections.
    ///
    /// Gives Kubernetes (kube-proxy / the EndpointSlice controller) time to
    /// observe the pod going NotReady and stop routing new traffic to it,
    /// before in-flight draining begins. Set to 0 to disable (e.g. when a
    /// `preStop` hook owns the delay instead).
    #[serde(default = "default_pre_stop_delay", with = "humantime_serde")]
    pub pre_stop_delay: Duration,

    /// Max request body size (bytes)
    ///
    /// Enforced whether the body is buffered or streamed: a `Content-Length`
    /// over the limit is answered `413` before anything is forwarded, and a
    /// body without one is counted as it streams and aborted once it passes
    /// the limit. `gateway.request_limits` can override this and adds
    /// header/URI limits.
    #[serde(default = "default_max_body_size")]
    pub max_body_size: usize,

    /// Stream request bodies to the upstream instead of buffering them.
    ///
    /// When `true` (the default), a body larger than `request_buffer_size`,
    /// or of unknown length (chunked, or HTTP/2 without `Content-Length`), is
    /// forwarded as it arrives with bounded memory, and is sent once, without
    /// retry. Bodies are still buffered for internal endpoints, for routes with
    /// `buffer_request_body: true` and when a middleware needs the body. Set to
    /// `false` to buffer every body in memory (up to `max_body_size`), as
    /// earlier releases did.
    #[serde(default = "default_true")]
    pub stream_request_bodies: bool,

    /// Largest request body, in bytes, that is buffered rather than streamed.
    ///
    /// A body whose length is known up front (`Content-Length`) and is at
    /// most this size is read into memory, so the proxy can retry it. Larger
    /// bodies, and bodies of unknown length, are streamed and never retried.
    /// Default: 1 MiB.
    #[serde(default = "default_request_buffer_size")]
    pub request_buffer_size: usize,

    /// Stream upstream response bodies to the client instead of buffering them.
    ///
    /// When `true` (the default), a proxied response's body is forwarded as it
    /// arrives with bounded memory, unless a middleware in the chain needs it
    /// (compressing a compressible response, caching it, rewriting it). Set to
    /// `false` to read every response body into memory first, as earlier
    /// releases did.
    #[serde(default = "default_true")]
    pub stream_response_bodies: bool,

    /// Most HTTP/1.1 connections open to one upstream instance at a time,
    /// counting those in use and those kept for reuse. A request that finds
    /// them all busy waits for one (bounded by its timeout). Default: 128.
    #[serde(default = "default_max_connections_per_upstream")]
    pub max_connections_per_upstream: usize,

    /// Gateway-wide request limits (body, headers, URI)
    #[serde(default)]
    pub request_limits: RequestLimitsConfig,

    /// TLS configuration
    #[serde(default)]
    pub tls: Option<TlsConfig>,

    /// Compression configuration
    #[serde(default)]
    pub compression: CompressionConfig,

    /// Internal route prefix (default: "__")
    /// Internal endpoints like admin, metrics, farp will use this prefix
    /// Example: "/__admin", "/__metrics", "/__farp"
    #[serde(default = "default_internal_prefix")]
    pub internal_route_prefix: Option<String>,

    /// Kubernetes-style health probe endpoints (`/livez`, `/readyz`, `/startupz`).
    #[serde(default)]
    pub probes: ProbeConfig,

    /// Reject requests whose `Host`/`:authority` disagrees with the negotiated
    /// TLS SNI (anti host-spoofing; also the correct HTTP/2 connection-coalescing
    /// response). Default `true`; disable for deployments that terminate TLS at an
    /// upstream proxy or where `Host` legitimately differs from the SNI.
    #[serde(default = "default_sni_check")]
    pub enforce_sni_check: bool,

    /// Security response headers added to every response. Disabled by default;
    /// set `enabled: true` to add HSTS, CSP, `X-Frame-Options`, etc.
    #[serde(default)]
    pub security_headers: SecurityHeadersConfig,

    /// HTTP/3 (QUIC) listener. Disabled by default; requires TLS.
    #[serde(default)]
    pub http3: Http3Config,
}

fn default_sni_check() -> bool {
    true
}

/// HTTP/3 (QUIC) listener configuration.
///
/// HTTP/3 runs on UDP alongside the TCP listener — it does not replace it.
/// Clients discover it through the `Alt-Svc` header advertised on TCP
/// responses, then race a QUIC connection against the existing one.
///
/// QUIC mandates TLS 1.3, so this requires `gateway.tls` to be configured;
/// enabling it without TLS is a configuration error.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Http3Config {
    /// Serve HTTP/3 on a UDP socket.
    #[serde(default)]
    pub enabled: bool,

    /// UDP port. `None` (the default) reuses the TCP listener's port, which is
    /// what clients expect and what makes `Alt-Svc` advertisement trivial.
    #[serde(default)]
    pub port: Option<u16>,

    /// Advertise `Alt-Svc` on HTTP/1.1 and HTTP/2 responses. Without this no
    /// browser will ever attempt HTTP/3, so turning it off effectively hides
    /// the listener from web clients.
    #[serde(default = "default_true")]
    pub alt_svc: bool,

    /// `ma=` (max-age) seconds in the advertised `Alt-Svc` header — how long a
    /// client may cache the fact that this origin speaks HTTP/3.
    #[serde(default = "default_alt_svc_max_age")]
    pub alt_svc_max_age: u64,

    /// Accept 0-RTT early data. Off by default: early-data requests are
    /// replayable by an on-path attacker, so this is only safe when every
    /// route reachable over it is idempotent.
    #[serde(default)]
    pub enable_0rtt: bool,

    /// Maximum concurrent bidirectional streams per QUIC connection.
    #[serde(default = "default_max_concurrent_streams")]
    pub max_concurrent_bidi_streams: u32,

    /// Idle timeout before an unused QUIC connection is dropped.
    #[serde(default = "default_h3_idle_timeout", with = "humantime_serde")]
    pub max_idle_timeout: Duration,
}

fn default_alt_svc_max_age() -> u64 {
    86400
}

fn default_max_concurrent_streams() -> u32 {
    256
}

fn default_h3_idle_timeout() -> Duration {
    Duration::from_secs(30)
}

impl Default for Http3Config {
    fn default() -> Self {
        Self {
            enabled: false,
            port: None,
            alt_svc: true,
            alt_svc_max_age: default_alt_svc_max_age(),
            enable_0rtt: false,
            max_concurrent_bidi_streams: default_max_concurrent_streams(),
            max_idle_timeout: default_h3_idle_timeout(),
        }
    }
}

impl Http3Config {
    /// The UDP port to bind, falling back to the TCP listener's port.
    #[must_use]
    pub fn udp_port(&self, listen: SocketAddr) -> u16 {
        self.port.unwrap_or_else(|| listen.port())
    }

    /// The `Alt-Svc` header value advertising this listener, e.g.
    /// `h3=":8443"; ma=86400`.
    #[must_use]
    pub fn alt_svc_value(&self, listen: SocketAddr) -> String {
        format!(
            "h3=\":{}\"; ma={}",
            self.udp_port(listen),
            self.alt_svc_max_age
        )
    }
}

fn default_internal_prefix() -> Option<String> {
    Some("__".to_string())
}

/// Health probe configuration.
///
/// These endpoints are served on the gateway listen port and are intended for
/// Kubernetes liveness/readiness/startup probes (and any external load
/// balancer health checks).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProbeConfig {
    /// Whether the probe endpoints are served.
    #[serde(default = "default_true")]
    pub enabled: bool,

    /// Liveness probe path (200 while the process is alive).
    #[serde(default = "default_liveness_path")]
    pub liveness_path: String,

    /// Readiness probe path (200 only when ready to serve new traffic).
    #[serde(default = "default_readiness_path")]
    pub readiness_path: String,

    /// Startup probe path (200 once the listener has bound).
    #[serde(default = "default_startup_path")]
    pub startup_path: String,

    /// When true, readiness waits for the first service-discovery sync to
    /// complete before reporting ready (only applies when discovery is
    /// configured).
    #[serde(default = "default_true")]
    pub require_discovery_sync: bool,
}

impl Default for ProbeConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            liveness_path: default_liveness_path(),
            readiness_path: default_readiness_path(),
            startup_path: default_startup_path(),
            require_discovery_sync: true,
        }
    }
}

fn default_liveness_path() -> String {
    "/livez".to_string()
}

fn default_readiness_path() -> String {
    "/readyz".to_string()
}

fn default_startup_path() -> String {
    "/startupz".to_string()
}

fn default_pre_stop_delay() -> Duration {
    Duration::from_secs(5)
}

/// TLS configuration
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TlsConfig {
    /// Certificate file path
    pub cert_file: String,

    /// Private key file path
    pub key_file: String,

    /// Optional client CA certificate for mTLS
    #[serde(default)]
    pub client_ca_file: Option<String>,

    /// Require client certificates (mutual TLS)
    #[serde(default)]
    pub require_client_cert: bool,

    /// Minimum TLS version (1.2 or 1.3)
    #[serde(default = "default_min_tls_version")]
    pub min_tls_version: String,

    /// Enable certificate reloading
    #[serde(default = "default_tls_cert_reload")]
    pub enable_cert_reload: bool,

    /// Certificate reload check interval in seconds
    #[serde(default = "default_tls_reload_interval")]
    pub reload_interval_secs: u64,
}

/// Compression configuration
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CompressionConfig {
    /// Enable compression
    #[serde(default = "default_compression_enabled")]
    pub enabled: bool,

    /// Compression level (1-9 for gzip/zstd, 1-11 for brotli)
    #[serde(default = "default_compression_level")]
    pub level: u32,

    /// Minimum response size to compress (in bytes)
    #[serde(default = "default_compression_min_size")]
    pub min_size: usize,

    /// Preferred compression algorithms in order
    #[serde(default = "default_compression_algorithms")]
    pub algorithms: Vec<String>,
}

impl Default for CompressionConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            level: 6,
            min_size: 1024, // 1KB
            algorithms: vec![
                "br".to_string(),   // brotli (best compression)
                "zstd".to_string(), // zstd (fast)
                "gzip".to_string(), // gzip (universal)
            ],
        }
    }
}

/// Security response headers configuration.
///
/// When `enabled`, the gateway adds the configured headers to every response.
/// Each header is added only when its value is set; the defaults below are
/// applied when the section is enabled without overrides. Disabled by default.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct SecurityHeadersConfig {
    /// Add the configured security headers to every response.
    pub enabled: bool,
    /// `Strict-Transport-Security` value (set to `null` to omit).
    pub hsts: Option<String>,
    /// `Content-Security-Policy` value.
    pub csp: Option<String>,
    /// `X-Frame-Options` value (e.g. `DENY`, `SAMEORIGIN`).
    pub frame_options: Option<String>,
    /// `X-Content-Type-Options` value (e.g. `nosniff`).
    pub content_type_options: Option<String>,
    /// `X-XSS-Protection` value.
    pub xss_protection: Option<String>,
    /// `Referrer-Policy` value.
    pub referrer_policy: Option<String>,
    /// `Permissions-Policy` value.
    pub permissions_policy: Option<String>,
}

impl Default for SecurityHeadersConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            hsts: Some("max-age=31536000; includeSubDomains".to_string()),
            csp: Some("default-src 'self'".to_string()),
            frame_options: Some("DENY".to_string()),
            content_type_options: Some("nosniff".to_string()),
            xss_protection: Some("1; mode=block".to_string()),
            referrer_policy: Some("strict-origin-when-cross-origin".to_string()),
            permissions_policy: None,
        }
    }
}

/// FARP (Forge API Gateway Registration Protocol) configuration
#[derive(Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct FarpConfig {
    /// Enable FARP service discovery and auto-routing
    pub enabled: bool,

    /// Watch interval for discovering service changes
    #[serde(with = "humantime_serde")]
    pub watch_interval: Duration,

    /// Schema cache TTL
    #[serde(with = "humantime_serde")]
    pub schema_cache_ttl: Duration,

    /// Discovery backend configuration
    #[serde(skip_serializing_if = "Option::is_none")]
    pub discovery: Option<FarpDiscoveryConfig>,

    /// Bind all FARP-discovered routes to a virtual gateway: scope them to a
    /// hostname (e.g. `api.example.cloud`) with service-scoped prefixes and attach
    /// them for policy inheritance. When unset, FARP routes are host-agnostic.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gateway: Option<FarpGatewayConfig>,

    /// Token that FARP callers must present to register, update or remove
    /// services (`Authorization: Bearer <token>` or `X-Octopus-Farp-Token`).
    /// Reads (GET, HEAD) stay open. Unset or empty leaves registration open.
    /// Never serialized: render it from the environment with
    /// `"${OCTOPUS_FARP_TOKEN}"`.
    #[serde(default, skip_serializing)]
    pub registration_token: Option<String>,
}

impl std::fmt::Debug for FarpConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FarpConfig")
            .field("enabled", &self.enabled)
            .field("watch_interval", &self.watch_interval)
            .field("schema_cache_ttl", &self.schema_cache_ttl)
            .field("discovery", &self.discovery)
            .field("gateway", &self.gateway)
            // The token itself must never reach a log line.
            .field(
                "registration_token",
                &self.registration_token.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

impl Default for FarpConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            watch_interval: Duration::from_secs(5),
            schema_cache_ttl: Duration::from_secs(300), // 5 minutes
            discovery: None,
            gateway: None,
            registration_token: None,
        }
    }
}

/// Binds FARP-discovered routes to a virtual gateway.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FarpGatewayConfig {
    /// Legacy single hostname FARP routes are scoped to (Gateway API syntax:
    /// exact `api.example.cloud` or wildcard `*.example.cloud`). Ignored when
    /// `hostnames` is set.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub hostname: String,
    /// Hostnames every FARP route lands on (exact hosts or `*.zone`
    /// wildcards). FARP routes match these hosts and no other. Wins over
    /// `hostname` when both are set.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hostnames: Vec<String>,
    /// Virtual gateway id attached to each FARP route (attribution / policy).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gateway_id: Option<String>,
    /// Default auth provider applied to FARP routes that don't set their own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_auth_provider: Option<String>,
    /// Rate-limit cap (requests per minute) applied to FARP routes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_rate_limit_per_minute: Option<u32>,
    /// Per-request timeout applied to FARP routes.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "humantime_serde"
    )]
    pub default_timeout: Option<Duration>,
}

impl FarpGatewayConfig {
    /// The hostnames FARP routes are bound to: `hostnames` when it is not
    /// empty, else `[hostname]` when that is set, else none. None means
    /// host-agnostic FARP routes that still carry the gateway policy.
    pub fn effective_hostnames(&self) -> Vec<String> {
        if !self.hostnames.is_empty() {
            self.hostnames.clone()
        } else if self.hostname.is_empty() {
            Vec::new()
        } else {
            vec![self.hostname.clone()]
        }
    }
}

/// FARP discovery backend configuration
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FarpDiscoveryConfig {
    /// Discovery backends
    #[serde(default)]
    pub backends: Vec<DiscoveryBackendConfig>,
}

/// Individual discovery backend configuration
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum DiscoveryBackendConfig {
    /// mDNS/Bonjour discovery
    Mdns {
        /// Enable this backend
        #[serde(default = "default_true")]
        enabled: bool,
        /// Backend-specific configuration
        config: MdnsDiscoveryConfig,
    },
    /// DNS-based discovery
    Dns {
        /// Enable this backend
        #[serde(default = "default_true")]
        enabled: bool,
        /// Backend-specific configuration
        config: DnsDiscoveryConfig,
    },
    /// Consul discovery
    Consul {
        /// Enable this backend
        #[serde(default = "default_true")]
        enabled: bool,
        /// Backend-specific configuration
        config: ConsulDiscoveryConfig,
    },
    /// Kubernetes discovery
    Kubernetes {
        /// Enable this backend
        #[serde(default = "default_true")]
        enabled: bool,
        /// Backend-specific configuration
        config: KubernetesDiscoveryConfig,
    },
}

/// mDNS discovery configuration
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MdnsDiscoveryConfig {
    /// Service type to discover
    pub service_type: String,
    /// mDNS domain
    pub domain: String,
    /// Watch interval
    #[serde(with = "humantime_serde")]
    pub watch_interval: Duration,
    /// Query timeout
    #[serde(with = "humantime_serde")]
    pub query_timeout: Duration,
    /// Enable IPv6 discovery
    #[serde(default = "default_true")]
    pub enable_ipv6: bool,
}

/// DNS discovery configuration
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DnsDiscoveryConfig {
    /// DNS server addresses
    pub servers: Vec<String>,
    /// Domain to query
    pub domain: String,
    /// Watch interval
    #[serde(with = "humantime_serde")]
    pub watch_interval: Duration,
}

/// Consul discovery configuration
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ConsulDiscoveryConfig {
    /// Consul address
    pub address: String,
    /// Datacenter
    pub datacenter: String,
    /// ACL token
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    /// Watch interval
    #[serde(with = "humantime_serde")]
    pub watch_interval: Duration,
}

/// Kubernetes discovery configuration
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct KubernetesDiscoveryConfig {
    /// Namespace to watch
    pub namespace: String,
    /// Label selector
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label_selector: Option<String>,
    /// Watch interval
    #[serde(with = "humantime_serde")]
    pub watch_interval: Duration,
    /// Prefer the `discovery.k8s.io/v1` EndpointSlice API (default: true).
    ///
    /// EndpointSlices reflect pod scale up/down (which the legacy Endpoints +
    /// Service watch misses). Falls back to Endpoints if the API is
    /// unavailable.
    #[serde(default = "default_true")]
    pub use_endpoint_slices: bool,
    /// Include endpoints whose `ready` condition is false/unknown (default: false).
    #[serde(default)]
    pub include_not_ready: bool,
}

/// Helper function for default true
fn default_true() -> bool {
    true
}

/// Upstream service configuration
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct UpstreamConfig {
    /// Unique name
    pub name: String,

    /// Service instances
    pub instances: Vec<InstanceConfig>,

    /// Load balancing policy
    #[serde(default = "default_lb_policy")]
    pub lb_policy: String,

    /// Health check configuration
    #[serde(default)]
    pub health_check: Option<HealthCheckConfig>,

    /// Circuit breaker configuration
    #[serde(default)]
    pub circuit_breaker: Option<CircuitBreakerConfig>,
}

impl UpstreamConfig {
    /// The load-balancing strategy `lb_policy` names. An unrecognized value
    /// falls back to round-robin, as every value did before the policy was
    /// honored.
    pub fn strategy(&self) -> octopus_core::LoadBalanceStrategy {
        octopus_core::LoadBalanceStrategy::from_policy(&self.lb_policy).unwrap_or_default()
    }

    /// The router cluster for this upstream: its instances with their
    /// weights, balanced by `lb_policy`.
    pub fn to_cluster(&self) -> octopus_core::UpstreamCluster {
        let mut cluster = octopus_core::UpstreamCluster::new(&self.name);
        cluster.strategy = self.strategy();
        for instance in &self.instances {
            let mut upstream =
                octopus_core::UpstreamInstance::new(&instance.id, &instance.host, instance.port);
            upstream.weight = instance.weight;
            cluster.add_instance(upstream);
        }
        cluster
    }
}

/// Instance configuration
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct InstanceConfig {
    /// Instance ID
    pub id: String,

    /// Host address
    pub host: String,

    /// Port
    pub port: u16,

    /// Weight for load balancing
    #[serde(default = "default_weight")]
    pub weight: u32,

    /// Metadata
    #[serde(default)]
    pub metadata: HashMap<String, String>,
}

/// Health check configuration
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HealthCheckConfig {
    /// Check type (http, tcp, grpc)
    #[serde(rename = "type")]
    pub check_type: String,

    /// Path for HTTP checks
    #[serde(default)]
    pub path: Option<String>,

    /// Interval between checks
    #[serde(with = "humantime_serde")]
    pub interval: Duration,

    /// Timeout for each check
    #[serde(with = "humantime_serde")]
    pub timeout: Duration,

    /// Healthy threshold
    #[serde(default = "default_healthy_threshold")]
    pub healthy_threshold: u32,

    /// Unhealthy threshold
    #[serde(default = "default_unhealthy_threshold")]
    pub unhealthy_threshold: u32,
}

/// Circuit breaker configuration
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CircuitBreakerConfig {
    /// Error threshold percentage
    pub error_threshold: f32,

    /// Minimum requests before activation
    pub min_requests: u32,

    /// Open state timeout
    #[serde(with = "humantime_serde")]
    pub timeout: Duration,
}

/// Every HTTP method a route with an empty `methods` list answers.
pub const ALL_METHODS: [&str; 7] = ["GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"];

/// Route configuration
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RouteConfig {
    /// Stable identifier for this route. Shared by every method and host copy
    /// the route expands into, so the whole route can be replaced or removed
    /// as one unit. Must be unique across `routes`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,

    /// Route path pattern
    pub path: String,

    /// HTTP methods. Empty means every method in [`ALL_METHODS`].
    #[serde(default)]
    pub methods: Vec<String>,

    /// Request hosts this route answers (`api.example.com` or
    /// `*.example.com`). Empty means any host.
    #[serde(default)]
    pub hosts: Vec<String>,

    /// Upstream name
    pub upstream: String,

    /// Priority (higher = matched first)
    #[serde(default)]
    pub priority: i32,

    /// Strip prefix
    #[serde(default)]
    pub strip_prefix: Option<String>,

    /// Add prefix
    #[serde(default)]
    pub add_prefix: Option<String>,

    /// Metadata
    #[serde(default)]
    pub metadata: HashMap<String, String>,

    /// Auth provider name (overrides global default_provider)
    #[serde(default)]
    pub auth_provider: Option<String>,

    /// Skip authentication for this route
    #[serde(default)]
    pub skip_auth: bool,

    /// Required roles for authorization
    #[serde(default)]
    pub require_roles: Vec<String>,

    /// Required scopes for authorization
    #[serde(default)]
    pub require_scopes: Vec<String>,

    /// Custom authorization rule (Rhai expression)
    #[serde(default)]
    pub authz_rule: Option<String>,

    /// Per-route request timeout override.
    ///
    /// Bounds each upstream attempt, from sending the request (the whole body,
    /// for a streamed upload) to receiving the response head, in place of
    /// `gateway.request_timeout`. Set it longer than `request_timeout` on
    /// upload routes so a long upload is not cut off.
    #[serde(default, with = "humantime_serde::option")]
    pub timeout: Option<Duration>,

    /// Always buffer this route's request bodies in memory (up to
    /// `gateway.max_body_size`) instead of streaming large ones, so they can
    /// be retried. Default `false`.
    #[serde(default)]
    pub buffer_request_body: bool,

    /// Per-route rate limit
    #[serde(default)]
    pub rate_limit: Option<RouteRateLimitConfig>,

    /// Per-route CORS override
    #[serde(default)]
    pub cors: Option<RouteCorsConfig>,

    // ── Proxy-mode fields ────────────────────────────────────────────────────
    /// How the request path is forwarded to the upstream.
    /// `"strip"` (default) applies the strip/add-prefix rewrite;
    /// `"passthrough"` forwards the original path untouched.
    #[serde(default)]
    pub path_mode: Option<String>,

    /// External upstream origin, e.g. `https://api.example.com:443`.
    /// When set, the route acts as a reverse proxy to this origin instead of
    /// the in-cluster upstream named by `upstream`.
    #[serde(default)]
    pub upstream_origin: Option<String>,

    /// Rewrite `Location` / `Content-Location` / `Refresh` response headers
    /// so that the client sees the gateway URL, not the upstream origin URL.
    #[serde(default)]
    pub rewrite_redirects: Option<bool>,

    /// Also rewrite the `Path=` attribute of `Set-Cookie` response headers.
    #[serde(default)]
    pub rewrite_cookie_path: Option<bool>,

    /// Verify the upstream TLS certificate (defaults to `true`).
    /// Set to `false` for self-signed or internal-CA certs.
    #[serde(default)]
    pub tls_verify: Option<bool>,
}

impl RouteConfig {
    /// The methods this route answers: `methods` uppercased and deduplicated
    /// (first occurrence wins the order), or every method in [`ALL_METHODS`]
    /// when `methods` is empty.
    pub fn effective_methods(&self) -> Vec<String> {
        if self.methods.is_empty() {
            return ALL_METHODS.iter().map(|m| (*m).to_string()).collect();
        }
        let mut methods: Vec<String> = Vec::with_capacity(self.methods.len());
        for method in &self.methods {
            let method = method.to_ascii_uppercase();
            if !methods.contains(&method) {
                methods.push(method);
            }
        }
        methods
    }

    /// Parse `hosts` into deduplicated host matchers, in declaration order.
    /// An empty `hosts` list yields a single [`octopus_router::HostMatch::Any`].
    pub fn host_matches(&self) -> octopus_core::Result<Vec<octopus_router::HostMatch>> {
        if self.hosts.is_empty() {
            return Ok(vec![octopus_router::HostMatch::Any]);
        }
        let mut matches: Vec<octopus_router::HostMatch> = Vec::with_capacity(self.hosts.len());
        for host in &self.hosts {
            let m = octopus_router::HostMatch::parse_pattern(host)
                .map_err(|e| octopus_core::Error::Config(format!("route {}: {e}", self.label())))?;
            if !matches.contains(&m) {
                matches.push(m);
            }
        }
        Ok(matches)
    }

    /// Expand this route into one router [`octopus_router::Route`] per
    /// effective method and host, each tagged with `id` and `origin`.
    pub fn to_routes(
        &self,
        origin: octopus_router::RouteOrigin,
    ) -> octopus_core::Result<Vec<octopus_router::Route>> {
        let hosts = self.host_matches()?;
        let methods = self.effective_methods();
        let mut routes = Vec::with_capacity(methods.len() * hosts.len());
        for method_str in &methods {
            let method: http::Method = method_str.parse().map_err(|_| {
                octopus_core::Error::Config(format!("Invalid HTTP method: {method_str}"))
            })?;
            for host in &hosts {
                routes.push(self.build_route(method.clone(), host.clone(), origin)?);
            }
        }
        Ok(routes)
    }

    /// Build the router route for one method and host.
    fn build_route(
        &self,
        method: http::Method,
        host: octopus_router::HostMatch,
        origin: octopus_router::RouteOrigin,
    ) -> octopus_core::Result<octopus_router::Route> {
        let mut builder = octopus_router::RouteBuilder::new()
            .id(self.id.as_deref())
            .origin(origin)
            .path(&self.path)
            .method(method)
            .host(host)
            .upstream_name(&self.upstream)
            .priority(self.priority)
            .auth_provider(self.auth_provider.as_deref())
            .skip_auth(self.skip_auth)
            .require_roles(&self.require_roles)
            .require_scopes(&self.require_scopes)
            .authz_rule(self.authz_rule.as_deref());

        if let Some(ref pfx) = self.strip_prefix {
            builder = builder.strip_prefix(pfx);
        }
        if let Some(ref pfx) = self.add_prefix {
            builder = builder.add_prefix(pfx);
        }
        if let Some(ref rl) = self.rate_limit {
            builder = builder.rate_limit(rl.requests_per_window, rl.window_size);
        }
        if let Some(timeout) = self.timeout {
            builder = builder.timeout(Some(timeout));
        }
        builder = builder.buffer_request_body(self.buffer_request_body);
        if let Some(ref cors_cfg) = self.cors {
            builder = builder.cors(Some(octopus_router::RouteCorsOverride {
                allowed_origins: cors_cfg.allowed_origins.clone(),
                allowed_methods: cors_cfg.allowed_methods.clone(),
                allowed_headers: cors_cfg.allowed_headers.clone(),
                allow_credentials: cors_cfg.allow_credentials,
                max_age: cors_cfg.max_age,
            }));
        }
        if let Some(spec) = self.proxy_spec() {
            builder = builder.proxy(Some(spec));
        }

        builder.build()
    }

    /// How errors name this route: its `id` when set, else its path.
    fn label(&self) -> String {
        match &self.id {
            Some(id) => format!("'{id}'"),
            None => format!("'{}'", self.path),
        }
    }

    /// Build a [`octopus_router::ProxySpec`] if any proxy field is set;
    /// returns `None` when no proxy fields are present so legacy routes are
    /// unaffected.
    pub fn proxy_spec(&self) -> Option<octopus_router::ProxySpec> {
        let any = self.path_mode.is_some()
            || self.upstream_origin.is_some()
            || self.rewrite_redirects.is_some()
            || self.rewrite_cookie_path.is_some();
        if !any {
            return None;
        }
        let origin = self.upstream_origin.as_ref().and_then(|u| {
            octopus_router::UpstreamOrigin::parse(u, self.tls_verify.unwrap_or(true))
        });
        Some(octopus_router::ProxySpec {
            origin,
            path_mode: match self.path_mode.as_deref() {
                Some("passthrough") => octopus_router::PathMode::Passthrough,
                Some("strip") | None => octopus_router::PathMode::Strip,
                Some(other) => {
                    tracing::warn!(path_mode = %other, "unrecognized path-mode; defaulting to strip");
                    octopus_router::PathMode::Strip
                }
            },
            rewrite_redirects: self.rewrite_redirects.unwrap_or(false),
            rewrite_cookie_path: self.rewrite_cookie_path.unwrap_or(false),
        })
    }
}

/// Plugin configuration
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PluginConfig {
    /// Plugin name
    pub name: String,

    /// Plugin type (static, dynamic)
    #[serde(default = "default_plugin_type")]
    pub plugin_type: String,

    /// Enabled
    #[serde(default = "default_enabled")]
    pub enabled: bool,

    /// Priority (higher = runs first)
    #[serde(default)]
    pub priority: i32,

    /// Configuration
    #[serde(default)]
    pub config: HashMap<String, serde_json::Value>,
}

/// Observability configuration
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ObservabilityConfig {
    /// Logging configuration
    pub logging: LoggingConfig,

    /// Metrics configuration
    pub metrics: MetricsConfig,

    /// Tracing configuration
    pub tracing: TracingConfig,
}

/// Logging configuration
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LoggingConfig {
    /// Log level
    pub level: String,

    /// Log format (json, text)
    pub format: String,
}

/// Metrics configuration
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MetricsConfig {
    /// Enable metrics
    pub enabled: bool,

    /// Metrics endpoint
    pub endpoint: String,
}

/// Tracing configuration
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TracingConfig {
    /// Enable tracing
    pub enabled: bool,

    /// Jaeger endpoint
    pub jaeger_endpoint: Option<String>,
}

// Default functions
fn default_timeout() -> Duration {
    Duration::from_secs(30)
}

fn default_shutdown_timeout() -> Duration {
    Duration::from_secs(30)
}

fn default_max_body_size() -> usize {
    10 * 1024 * 1024 // 10 MB
}

fn default_request_buffer_size() -> usize {
    1024 * 1024 // 1 MiB
}

fn default_max_connections_per_upstream() -> usize {
    128
}

fn default_lb_policy() -> String {
    "round_robin".to_string()
}

fn default_weight() -> u32 {
    1
}

fn default_healthy_threshold() -> u32 {
    2
}

fn default_unhealthy_threshold() -> u32 {
    3
}

fn default_plugin_type() -> String {
    "static".to_string()
}

fn default_enabled() -> bool {
    true
}

fn default_compression_enabled() -> bool {
    true
}

fn default_compression_level() -> u32 {
    6
}

fn default_compression_min_size() -> usize {
    1024
}

fn default_compression_algorithms() -> Vec<String> {
    vec!["br".to_string(), "zstd".to_string(), "gzip".to_string()]
}

fn default_min_tls_version() -> String {
    "1.2".to_string()
}

fn default_tls_cert_reload() -> bool {
    true
}

fn default_tls_reload_interval() -> u64 {
    300 // 5 minutes
}

impl Default for ObservabilityConfig {
    fn default() -> Self {
        Self {
            logging: LoggingConfig {
                level: "info".to_string(),
                format: "text".to_string(),
            },
            metrics: MetricsConfig {
                enabled: true,
                endpoint: "/metrics".to_string(),
            },
            tracing: TracingConfig {
                enabled: false,
                jaeger_endpoint: None,
            },
        }
    }
}

// ============================================================================
// Authentication & Authorization Configuration
// ============================================================================

/// Auth provider definition (tagged by type)
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AuthProviderConfig {
    /// JWT token validation with static keys
    Jwt(JwtProviderConfig),
    /// OIDC provider with auto-discovery and JWKS refresh
    Oidc(OidcProviderConfig),
    /// API key authentication
    ApiKey(ApiKeyProviderConfig),
    /// Delegate auth to external service
    ForwardAuth(ForwardAuthProviderConfig),
    /// Mutual TLS client certificate
    Mtls(MtlsProviderConfig),
    /// RFC 7662 OAuth2 token introspection (e.g. an authsome identity service)
    Introspection(IntrospectionProviderConfig),
    /// Per-tenant token introspection where the endpoint is derived from the
    /// request host's convention-resolved namespace (collapses the per-tenant
    /// gateway's auth into the edge).
    ConventionAuth(ConventionAuthProviderConfig),
}

/// JWT provider configuration
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct JwtProviderConfig {
    /// HMAC secret for HS256/HS384/HS512
    #[serde(default)]
    pub secret: Option<String>,
    /// RSA/ECDSA public key (PEM string)
    #[serde(default)]
    pub public_key: Option<String>,
    /// Path to public key file
    #[serde(default)]
    pub public_key_file: Option<String>,
    /// Algorithm (HS256, RS256, ES256, etc.)
    #[serde(default = "default_jwt_algorithm")]
    pub algorithm: String,
    /// Expected issuer claim
    #[serde(default)]
    pub issuer: Option<String>,
    /// Expected audience claim
    #[serde(default)]
    pub audience: Option<String>,
    /// Header to extract token from
    #[serde(default = "default_auth_header")]
    pub header_name: String,
    /// Token prefix to strip
    #[serde(default = "default_token_prefix")]
    pub token_prefix: String,
}

/// OIDC provider configuration with auto-discovery
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OidcProviderConfig {
    /// OIDC issuer URL (e.g., https://accounts.google.com)
    pub issuer_url: String,
    /// Expected audience
    #[serde(default)]
    pub audience: Option<String>,
    /// JWKS key refresh interval
    #[serde(default = "default_jwks_refresh", with = "humantime_serde")]
    pub jwks_refresh_interval: Duration,
    /// Required scopes
    #[serde(default)]
    pub required_scopes: Vec<String>,
    /// Header to extract token from
    #[serde(default = "default_auth_header")]
    pub header_name: String,
    /// Token prefix
    #[serde(default = "default_token_prefix")]
    pub token_prefix: String,
    /// Fallback provider name if OIDC discovery fails
    #[serde(default)]
    pub fallback_provider: Option<String>,
}

/// API key provider configuration
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ApiKeyProviderConfig {
    /// Header name for API key
    #[serde(default = "default_apikey_header")]
    pub header_name: String,
    /// Optional query parameter for API key
    #[serde(default)]
    pub query_param: Option<String>,
    /// Static API key entries
    #[serde(default)]
    pub keys: Vec<ApiKeyEntry>,
    /// External validator URL (POST with key in body)
    #[serde(default)]
    pub external_validator: Option<String>,
}

/// Static API key entry
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ApiKeyEntry {
    /// The API key value
    pub key: String,
    /// Human-readable name for the key holder
    pub name: String,
    /// Allowed scopes
    #[serde(default)]
    pub scopes: Vec<String>,
    /// Per-key rate limit (requests/minute)
    #[serde(default)]
    pub rate_limit: Option<u32>,
}

/// Forward auth provider configuration
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ForwardAuthProviderConfig {
    /// External auth service endpoint
    pub endpoint: String,
    /// Headers to forward to auth service
    #[serde(default = "default_forward_headers")]
    pub forward_headers: Vec<String>,
    /// Headers to copy from auth response back to upstream request
    #[serde(default = "default_response_headers")]
    pub response_headers: Vec<String>,
    /// Auth service timeout
    #[serde(default = "default_forward_auth_timeout", with = "humantime_serde")]
    pub timeout: Duration,
    /// Cache auth responses by token hash
    #[serde(default, with = "humantime_serde::option")]
    pub cache_ttl: Option<Duration>,
}

/// RFC 7662 token introspection provider configuration.
///
/// Verifies an incoming bearer token by POSTing it (form-encoded, per RFC 7662)
/// to an external introspection endpoint and reading the returned identity. This
/// is the standards-based way to accept opaque tokens issued by an external
/// identity service (e.g. authsome's `/v1/introspect`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct IntrospectionProviderConfig {
    /// Introspection endpoint URL (RFC 7662).
    pub endpoint: String,
    /// Header to extract the incoming token from.
    #[serde(default = "default_auth_header")]
    pub header_name: String,
    /// Token prefix to strip before introspection (e.g. "Bearer ").
    #[serde(default = "default_token_prefix")]
    pub token_prefix: String,
    /// Optional client id for HTTP Basic auth to the introspection endpoint.
    #[serde(default)]
    pub client_id: Option<String>,
    /// Optional client secret for HTTP Basic auth to the introspection endpoint.
    #[serde(default)]
    pub client_secret: Option<String>,
    /// Response JSON field used as the principal id (default "sub").
    #[serde(default = "default_subject_field")]
    pub subject_field: String,
    /// Response JSON field carrying roles (array or comma-delimited string). Optional.
    #[serde(default)]
    pub roles_field: Option<String>,
    /// Response JSON field carrying scopes (RFC 7662 `scope` is space-delimited).
    #[serde(default = "default_scope_field")]
    pub scope_field: String,
    /// Introspection request timeout.
    #[serde(default = "default_forward_auth_timeout", with = "humantime_serde")]
    pub timeout: Duration,
}

fn default_subject_field() -> String {
    "sub".to_string()
}

fn default_scope_field() -> String {
    "scope".to_string()
}

/// Convention auth provider configuration.
///
/// Derives the introspection endpoint per request from the request host's
/// convention-resolved namespace, so one provider serves every tenant. See
/// `octopus_auth::ConventionAuthProvider`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ConventionAuthProviderConfig {
    /// Base domain, e.g. `example.cloud` (matches `*.example.cloud`).
    pub base_domain: String,
    /// Label layout left-to-right: `service`, `namespace` (alias `tenant`), or
    /// `ignore`. E.g. `["namespace"]` maps `acme.example.cloud` → namespace `acme`.
    pub layout: Vec<String>,
    /// Introspection endpoint template; `{namespace}` is replaced with the
    /// resolved namespace, e.g. `http://authsome.{namespace}.svc/v1/introspect`.
    pub endpoint_template: String,
    /// Header to extract the incoming token from.
    #[serde(default = "default_auth_header")]
    pub header_name: String,
    /// Token prefix to strip before introspection (e.g. "Bearer ").
    #[serde(default = "default_token_prefix")]
    pub token_prefix: String,
    /// Optional client id for HTTP Basic auth to the introspection endpoint.
    #[serde(default)]
    pub client_id: Option<String>,
    /// Optional client secret for HTTP Basic auth to the introspection endpoint.
    #[serde(default)]
    pub client_secret: Option<String>,
    /// Response JSON field used as the principal id (default "sub").
    #[serde(default = "default_subject_field")]
    pub subject_field: String,
    /// Response JSON field carrying roles (array or comma-delimited). Optional.
    #[serde(default)]
    pub roles_field: Option<String>,
    /// Response JSON field carrying scopes (space-delimited per RFC 7662).
    #[serde(default = "default_scope_field")]
    pub scope_field: String,
    /// Introspection request timeout.
    #[serde(default = "default_forward_auth_timeout", with = "humantime_serde")]
    pub timeout: Duration,
}

/// mTLS provider configuration
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MtlsProviderConfig {
    /// Client CA certificate file
    pub client_ca_file: String,
    /// Require client certificate
    #[serde(default = "default_true")]
    pub require_client_cert: bool,
    /// Extract CN as principal ID
    #[serde(default = "default_true")]
    pub extract_cn_as_principal: bool,
    /// Map certificate CN patterns to roles
    #[serde(default)]
    pub cn_to_roles: HashMap<String, Vec<String>>,
}

/// Global authentication settings
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AuthConfig {
    /// Default auth provider name (applied to routes without explicit provider)
    pub default_provider: Option<String>,
    /// Enforce authentication globally (all routes require auth unless skip_auth)
    pub global_enforce: bool,
    /// Paths to skip authentication (supports wildcards)
    pub skip_paths: Vec<String>,
    /// Header to inject authenticated principal ID
    pub principal_header: String,
    /// Header to inject authenticated principal roles
    pub roles_header: String,
    /// Header to inject authenticated scopes
    pub scopes_header: String,
    /// Cache validated tokens for this duration
    #[serde(with = "humantime_serde")]
    pub token_cache_ttl: Duration,
    /// Error response format ("json" or "text")
    pub error_format: String,
    /// Authorization settings
    pub authz: AuthzConfig,
}

impl Default for AuthConfig {
    fn default() -> Self {
        Self {
            default_provider: None,
            global_enforce: false,
            skip_paths: vec![],
            principal_header: "X-Auth-Principal".to_string(),
            roles_header: "X-Auth-Roles".to_string(),
            scopes_header: "X-Auth-Scopes".to_string(),
            token_cache_ttl: Duration::from_secs(60),
            error_format: "json".to_string(),
            authz: AuthzConfig::default(),
        }
    }
}

/// Authorization configuration
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AuthzConfig {
    /// Authz engine to use
    pub engine: AuthzEngine,
    /// Global authorization rules (applied to all authenticated requests)
    pub global_rules: Vec<AuthzRule>,
    /// OPA integration settings
    pub opa: Option<OpaConfig>,
    /// OpenID AuthZEN PDP integration settings (e.g. a warden authorization service)
    #[serde(default)]
    pub authzen: Option<AuthZenConfig>,
}

impl Default for AuthzConfig {
    fn default() -> Self {
        Self {
            engine: AuthzEngine::Rhai,
            global_rules: vec![],
            opa: None,
            authzen: None,
        }
    }
}

/// Authorization engine selection
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum AuthzEngine {
    /// Built-in Rhai scripting engine
    Rhai,
    /// External Open Policy Agent
    Opa,
    /// Both: Rhai for inline rules, OPA for complex policies
    Both,
    /// External OpenID AuthZEN Authorization API PDP (e.g. warden)
    AuthZen,
}

/// OPA (Open Policy Agent) configuration
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OpaConfig {
    /// OPA REST API endpoint
    pub endpoint: String,
    /// Request timeout
    #[serde(default = "default_opa_timeout", with = "humantime_serde")]
    pub timeout: Duration,
    /// Cache OPA decisions
    #[serde(default = "default_opa_cache_ttl", with = "humantime_serde")]
    pub cache_ttl: Duration,
    /// Allow request if OPA is unreachable
    #[serde(default)]
    pub fail_open: bool,
}

/// OpenID AuthZEN Authorization API 1.0 PDP configuration.
///
/// Sends `{subject, action, resource, context}` evaluation requests to a
/// standards-compliant Policy Decision Point and reads a boolean `decision`.
/// This is the vendor-neutral way to delegate authorization to an external
/// engine (e.g. warden).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AuthZenConfig {
    /// AuthZEN evaluation endpoint (e.g. `https://pdp.internal/access/v1/evaluation`).
    pub endpoint: String,
    /// Subject type sent in the evaluation request (default "user").
    #[serde(default = "default_authzen_subject_type")]
    pub subject_type: String,
    /// Resource type sent in the evaluation request (default "route").
    #[serde(default = "default_authzen_resource_type")]
    pub resource_type: String,
    /// Request timeout.
    #[serde(default = "default_opa_timeout", with = "humantime_serde")]
    pub timeout: Duration,
    /// Cache decisions for this duration.
    #[serde(default = "default_opa_cache_ttl", with = "humantime_serde")]
    pub cache_ttl: Duration,
    /// Allow the request if the PDP is unreachable.
    #[serde(default)]
    pub fail_open: bool,
}

fn default_authzen_subject_type() -> String {
    "user".to_string()
}

fn default_authzen_resource_type() -> String {
    "route".to_string()
}

/// Authorization rule
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AuthzRule {
    /// Rule name
    pub name: String,
    /// Rule description
    #[serde(default)]
    pub description: Option<String>,
    /// Override engine for this rule
    #[serde(default)]
    pub engine: Option<AuthzEngine>,
    /// Rule expression (Rhai script or OPA policy path)
    pub rule: String,
    /// How to read the result of a Rhai expression
    #[serde(default)]
    pub action: AuthzAction,
}

/// What a true Rhai expression means in a global rule. A rule that cannot be
/// evaluated refuses the request with either action, and neither changes the
/// decision of an external engine.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "snake_case")]
pub enum AuthzAction {
    /// The expression must be true, or the request is refused
    #[default]
    Allow,
    /// The request is refused when the expression is true
    Deny,
}

/// Global CORS configuration
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CorsGlobalConfig {
    /// Allowed origins (use ["*"] carefully)
    #[serde(default)]
    pub allowed_origins: Vec<String>,
    /// Allowed HTTP methods
    #[serde(default = "default_cors_methods")]
    pub allowed_methods: Vec<String>,
    /// Allowed request headers
    #[serde(default)]
    pub allowed_headers: Vec<String>,
    /// Exposed response headers
    #[serde(default)]
    pub exposed_headers: Vec<String>,
    /// Preflight cache max age in seconds
    #[serde(default = "default_cors_max_age")]
    pub max_age: u64,
    /// Allow credentials (cookies, auth headers)
    #[serde(default)]
    pub allow_credentials: bool,
}

/// Per-route CORS override
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RouteCorsConfig {
    /// Allowed origins
    #[serde(default)]
    pub allowed_origins: Vec<String>,
    /// Allowed methods
    #[serde(default)]
    pub allowed_methods: Vec<String>,
    /// Allowed headers
    #[serde(default)]
    pub allowed_headers: Vec<String>,
    /// Allow credentials
    #[serde(default)]
    pub allow_credentials: bool,
    /// Max age (seconds)
    #[serde(default = "default_cors_max_age")]
    pub max_age: u64,
}

/// Per-route rate limit configuration
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RouteRateLimitConfig {
    /// Requests allowed per window
    pub requests_per_window: u32,
    /// Window duration
    #[serde(with = "humantime_serde")]
    pub window_size: Duration,
}

/// Admin dashboard configuration
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
#[derive(Default)]
pub struct AdminConfig {
    /// Auth provider name for protecting admin dashboard (None = no auth)
    pub auth_provider: Option<String>,
    /// IP allowlist for admin access (empty = all allowed)
    pub allowed_ips: Vec<String>,
    /// Refuse to start unless admin credentials are configured: the
    /// `OCTOPUS_ADMIN_PASSWORD` or `OCTOPUS_ADMIN_API_TOKEN` environment
    /// variable, or `auth_provider`. Default `false`.
    pub require_auth: bool,
    /// Address of a second, plain-HTTP listener that serves the admin UI,
    /// admin API, FARP registration, metrics and probes. When set, the
    /// gateway listener stops serving those paths and only proxies (probes
    /// still answer on both). Unset keeps everything on `gateway.listen`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listen: Option<SocketAddr>,
}

// Auth config defaults
fn default_jwt_algorithm() -> String {
    "HS256".to_string()
}

fn default_auth_header() -> String {
    "Authorization".to_string()
}

fn default_token_prefix() -> String {
    "Bearer ".to_string()
}

fn default_jwks_refresh() -> Duration {
    Duration::from_secs(3600) // 1 hour
}

fn default_apikey_header() -> String {
    "X-API-Key".to_string()
}

fn default_forward_headers() -> Vec<String> {
    vec![
        "Authorization".to_string(),
        "Cookie".to_string(),
        "X-Forwarded-For".to_string(),
    ]
}

fn default_response_headers() -> Vec<String> {
    vec![
        "X-Auth-Subject".to_string(),
        "X-Auth-Role".to_string(),
        "X-Auth-Scopes".to_string(),
    ]
}

fn default_forward_auth_timeout() -> Duration {
    Duration::from_secs(5)
}

fn default_opa_timeout() -> Duration {
    Duration::from_millis(100)
}

fn default_opa_cache_ttl() -> Duration {
    Duration::from_secs(300)
}

fn default_cors_methods() -> Vec<String> {
    vec![
        "GET".to_string(),
        "POST".to_string(),
        "PUT".to_string(),
        "DELETE".to_string(),
        "OPTIONS".to_string(),
    ]
}

fn default_cors_max_age() -> u64 {
    3600
}

// ============================================================================
// gRPC Configuration
// ============================================================================

/// gRPC gateway configuration
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct GrpcConfig {
    /// Enable gRPC proxying
    pub enabled: bool,
    /// Maximum message size in bytes (default: 4MB)
    pub max_message_size: usize,
    /// Enable gRPC reflection proxy
    pub enable_reflection: bool,
    /// Enable gRPC-Web support (HTTP/1.1 compatible)
    pub enable_grpc_web: bool,
    /// Propagate gRPC deadlines to upstreams
    pub deadline_propagation: bool,
    /// Explicit gRPC service-to-upstream mapping
    /// Key: fully qualified service name (e.g., "users.UserService")
    /// Value: upstream name
    #[serde(default)]
    pub services: HashMap<String, String>,
}

impl Default for GrpcConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_message_size: 4 * 1024 * 1024, // 4MB
            enable_reflection: false,
            enable_grpc_web: false,
            deadline_propagation: true,
            services: HashMap::new(),
        }
    }
}

// ============================================================================
// GraphQL Configuration
// ============================================================================

/// GraphQL gateway configuration.
///
/// When `enabled`, requests to `endpoint` are parsed and policy-checked before
/// being proxied to the upstream declared by the matching route. Disabled by
/// default so existing deployments are unaffected.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct GraphQLConfig {
    /// Enable the GraphQL-aware gateway layer.
    pub enabled: bool,
    /// Endpoint path that GraphQL requests are served on.
    pub endpoint: String,
    /// Serve the GraphiQL IDE on `GET {endpoint}` with an HTML `Accept` header.
    pub playground: bool,
    /// Allow introspection queries (`__schema` / `__type`).
    pub introspection: bool,
    /// Reject operations whose selection nesting exceeds this depth.
    pub max_depth: usize,
    /// Reject operations whose field count (approximate cost) exceeds this value.
    pub max_complexity: usize,
}

impl Default for GraphQLConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            endpoint: "/graphql".to_string(),
            playground: true,
            introspection: true,
            max_depth: 15,
            max_complexity: 1000,
        }
    }
}

/// Gateway-wide request limits. Header and URI limits (and a declared
/// `Content-Length`) are enforced before the request body is read; the body
/// size is also counted as the body is buffered or streamed.
///
/// Each limit is opt-in via `Option`. `None` means "not enforced", so upgrading
/// an existing deployment cannot start rejecting traffic that worked before.
/// The one exception is the body limit, which falls back to the long-documented
/// `gateway.max_body_size` when unset — that knob already promised enforcement.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct RequestLimitsConfig {
    /// Enforce these limits. Disable to opt out entirely.
    pub enabled: bool,
    /// Max request body size in bytes. When `None`, falls back to
    /// `gateway.max_body_size`.
    pub max_body_size: Option<usize>,
    /// Max total size of all request headers in bytes. `None` = not enforced.
    ///
    /// 8192 is a common choice, but large cookies or JWT-bearing
    /// `Authorization` headers can exceed it, so there is no default.
    pub max_header_size: Option<usize>,
    /// Max request URI length in bytes. `None` = not enforced.
    pub max_uri_length: Option<usize>,
    /// Body-too-large message. Defaults to "Request body too large".
    pub body_size_error_message: Option<String>,
    /// Headers-too-large message. Defaults to "Request headers too large".
    pub header_size_error_message: Option<String>,
    /// URI-too-long message. Defaults to "Request URI too long".
    pub uri_length_error_message: Option<String>,
}

impl Default for RequestLimitsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_body_size: None,
            max_header_size: None,
            max_uri_length: None,
            body_size_error_message: None,
            header_size_error_message: None,
            uri_length_error_message: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use octopus_router::{HostMatch, RouteOrigin};

    #[test]
    fn farp_registration_token_is_read_but_never_serialized_or_debugged() {
        let farp: FarpConfig =
            serde_yaml::from_str("enabled: true\nregistration_token: s3cret-farp\n").unwrap();
        assert_eq!(farp.registration_token.as_deref(), Some("s3cret-farp"));
        assert!(!serde_yaml::to_string(&farp)
            .unwrap()
            .contains("s3cret-farp"));
        assert!(!serde_json::to_string(&farp)
            .unwrap()
            .contains("s3cret-farp"));
        assert!(!format!("{farp:?}").contains("s3cret-farp"));
        assert_eq!(FarpConfig::default().registration_token, None);
    }

    #[test]
    fn farp_gateway_accepts_hostname_or_hostnames() {
        let gateway = |yaml: &str| -> FarpGatewayConfig { serde_yaml::from_str(yaml).unwrap() };

        assert_eq!(
            gateway("hostname: a.dev\n").effective_hostnames(),
            vec!["a.dev".to_string()]
        );
        assert_eq!(
            gateway("hostnames: [a.dev, b.dev]\n").effective_hostnames(),
            vec!["a.dev".to_string(), "b.dev".to_string()]
        );
        assert_eq!(
            gateway("hostname: old.dev\nhostnames: [a.dev, b.dev]\n").effective_hostnames(),
            vec!["a.dev".to_string(), "b.dev".to_string()]
        );
        assert!(gateway("gateway_id: gw\n").effective_hostnames().is_empty());

        let config: Config = serde_yaml::from_str(
            "gateway: {listen: '127.0.0.1:8080'}\n\
             farp:\n  enabled: true\n  gateway:\n    hostnames: ['*.acme.dev', api.acme.dev]\n",
        )
        .unwrap();
        crate::validate_config(&config).unwrap();
        let hosts: Vec<HostMatch> = config
            .farp
            .gateway
            .unwrap()
            .effective_hostnames()
            .iter()
            .map(|h| HostMatch::parse_pattern(h).unwrap())
            .collect();
        assert_eq!(
            hosts,
            vec![
                HostMatch::Wildcard(".acme.dev".into()),
                HostMatch::Exact("api.acme.dev".into())
            ]
        );
    }

    fn farp_config(farp: &str) -> Config {
        serde_yaml::from_str(&format!(
            "gateway: {{listen: '127.0.0.1:8080'}}\nfarp: {farp}\n"
        ))
        .unwrap()
    }

    #[test]
    fn farp_gateway_rejects_a_bad_hostname() {
        let config = farp_config("{enabled: true, gateway: {hostnames: [ok.dev, 'api.*.dev']}}");
        let err = crate::validate_config(&config).unwrap_err().to_string();
        assert!(err.contains("farp.gateway.hostnames[1]"), "{err}");
        assert!(err.contains("api.*.dev"), "{err}");

        let config = farp_config("{enabled: true, gateway: {hostnames: ['*']}}");
        assert!(crate::validate_config(&config).is_err());
    }

    #[test]
    fn farp_hostnames_are_not_checked_while_farp_is_off() {
        let config = farp_config("{enabled: false, gateway: {hostnames: ['api.*.dev']}}");
        crate::validate_config(&config).unwrap();
    }

    #[test]
    fn legacy_farp_hostname_loads_as_leniently_as_before() {
        for hostname in ["'*'", "''", "my_svc.local", "api.*.dev"] {
            let config = farp_config(&format!(
                "{{enabled: true, gateway: {{hostname: {hostname}, gateway_id: g}}}}"
            ));
            crate::validate_config(&config)
                .unwrap_or_else(|e| panic!("hostname {hostname} should load: {e}"));
        }
    }

    #[test]
    fn request_limits_default_is_enabled_and_falls_back_for_body() {
        let limits = RequestLimitsConfig::default();
        assert!(limits.enabled);
        // None everywhere: only the body limit is active, via the
        // gateway.max_body_size fallback resolved at construction time.
        assert_eq!(limits.max_body_size, None);
        assert_eq!(limits.max_header_size, None);
        assert_eq!(limits.max_uri_length, None);
    }

    #[test]
    fn gateway_config_defaults_request_limits_when_absent() {
        // An existing config file with no request_limits block must still parse.
        let yaml = "listen: \"0.0.0.0:8080\"\n";
        let gateway: GatewayConfig = serde_yaml::from_str(yaml).unwrap();
        assert!(gateway.request_limits.enabled);
        assert_eq!(gateway.request_limits.max_body_size, None);
    }

    #[test]
    fn gateway_config_parses_request_limits_block() {
        let yaml = r#"
listen: "0.0.0.0:8080"
request_limits:
  max_body_size: 2048
  max_header_size: 16384
  body_size_error_message: "too big"
"#;
        let gateway: GatewayConfig = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(gateway.request_limits.max_body_size, Some(2048));
        assert_eq!(gateway.request_limits.max_header_size, Some(16384));
        assert_eq!(gateway.request_limits.max_uri_length, None);
        assert_eq!(
            gateway.request_limits.body_size_error_message.as_deref(),
            Some("too big")
        );
    }

    #[test]
    fn route_config_parses_proxy_fields() {
        let yaml = r#"
path: /example
upstream: example
strip_prefix: /example
path_mode: strip
rewrite_redirects: true
upstream_origin: https://api.example.com:443
"#;
        let rc: RouteConfig = serde_yaml::from_str(yaml).unwrap();
        let spec = rc.proxy_spec().unwrap();
        assert_eq!(spec.path_mode, octopus_router::PathMode::Strip);
        assert!(spec.rewrite_redirects);
        let o = spec.origin.unwrap();
        assert_eq!(o.host, "api.example.com");
        assert_eq!(o.port, 443);
        assert_eq!(o.scheme, octopus_router::Scheme::Https);
    }

    #[test]
    fn http3_config_defaults_are_off_and_replay_safe() {
        let cfg = Http3Config::default();
        assert!(!cfg.enabled, "HTTP/3 must be opt-in");
        assert_eq!(cfg.port, None, "None means reuse the TCP listener port");
        assert!(cfg.alt_svc, "clients need Alt-Svc to discover h3");
        assert_eq!(cfg.alt_svc_max_age, 86400);
        assert!(
            !cfg.enable_0rtt,
            "0-RTT early data is replayable and must be opt-in"
        );
    }

    #[test]
    fn gateway_config_parses_http3_block() {
        let yaml = r#"
listen: "0.0.0.0:8080"
http3:
  enabled: true
  port: 8443
  alt_svc_max_age: 3600
  enable_0rtt: true
"#;
        let cfg: GatewayConfig = serde_yaml::from_str(yaml).unwrap();
        assert!(cfg.http3.enabled);
        assert_eq!(cfg.http3.port, Some(8443));
        assert_eq!(cfg.http3.alt_svc_max_age, 3600);
        assert!(cfg.http3.enable_0rtt);
    }

    #[test]
    fn http3_advertised_port_falls_back_to_the_listener_port() {
        let listen: SocketAddr = "0.0.0.0:8080".parse().unwrap();

        let default_port = Http3Config::default();
        assert_eq!(default_port.udp_port(listen), 8080);

        let explicit = Http3Config {
            port: Some(8443),
            ..Http3Config::default()
        };
        assert_eq!(explicit.udp_port(listen), 8443);
    }

    #[test]
    fn graphql_config_defaults() {
        let cfg = GraphQLConfig::default();
        assert!(!cfg.enabled);
        assert_eq!(cfg.endpoint, "/graphql");
        assert!(cfg.playground);
        assert!(cfg.introspection);
        assert_eq!(cfg.max_depth, 15);
        assert_eq!(cfg.max_complexity, 1000);
    }

    #[test]
    fn graphql_config_deserializes_partial_yaml() {
        let yaml = "enabled: true\nmax_depth: 8\n";
        let cfg: GraphQLConfig = serde_yaml::from_str(yaml).unwrap();
        assert!(cfg.enabled);
        assert_eq!(cfg.max_depth, 8);
        // unspecified fields fall back to defaults
        assert_eq!(cfg.endpoint, "/graphql");
        assert!(cfg.introspection);
    }

    #[test]
    fn test_default_values() {
        assert_eq!(default_timeout(), Duration::from_secs(30));
        assert_eq!(default_max_body_size(), 10 * 1024 * 1024);
        assert_eq!(default_lb_policy(), "round_robin");
        assert_eq!(default_weight(), 1);
    }

    #[test]
    fn upstream_to_cluster_carries_lb_policy_and_weights() {
        use octopus_core::LoadBalanceStrategy;
        let upstream: UpstreamConfig = serde_yaml::from_str(
            "name: web\nlb_policy: Weighted\ninstances:\n  - {id: a, host: h, port: 1, weight: 5}\n  - {id: b, host: h, port: 2}\n",
        )
        .unwrap();
        let cluster = upstream.to_cluster();
        assert_eq!(cluster.name, "web");
        assert_eq!(cluster.strategy, LoadBalanceStrategy::WeightedRoundRobin);
        let weights: Vec<u32> = cluster.instances.iter().map(|i| i.weight).collect();
        assert_eq!(weights, [5, 1]);

        for (policy, strategy) in [
            ("round_robin", LoadBalanceStrategy::RoundRobin),
            ("least_conn", LoadBalanceStrategy::LeastConnections),
            ("least_connections", LoadBalanceStrategy::LeastConnections),
            ("random", LoadBalanceStrategy::Random),
            ("ip_hash", LoadBalanceStrategy::IpHash),
            ("no-such-policy", LoadBalanceStrategy::RoundRobin),
        ] {
            let mut u = upstream.clone();
            u.lb_policy = policy.to_string();
            assert_eq!(u.to_cluster().strategy, strategy, "{policy}");
        }
    }

    #[test]
    fn test_observability_default() {
        let config = ObservabilityConfig::default();
        assert_eq!(config.logging.level, "info");
        assert!(config.metrics.enabled);
        assert!(!config.tracing.enabled);
    }

    #[test]
    fn kubernetes_section_defaults_off() {
        let cfg: Config = serde_yaml::from_str("gateway:\n  listen: \"0.0.0.0:8080\"\n").unwrap();
        assert!(!cfg.kubernetes.enabled, "operator off by default");
        assert_eq!(cfg.kubernetes.gateway_class, "octopus");
        assert!(cfg.kubernetes.leader_election);
        assert!(cfg.kubernetes.watch_namespaces.is_empty());
    }

    #[test]
    fn kubernetes_section_parses_overrides() {
        let yaml = "gateway:\n  listen: \"0.0.0.0:8080\"\n\
            kubernetes:\n  enabled: true\n  gateway_class: edge\n  \
            watch_namespaces: [team-a, team-b]\n  leader_election: false\n";
        let cfg: Config = serde_yaml::from_str(yaml).unwrap();
        assert!(cfg.kubernetes.enabled);
        assert_eq!(cfg.kubernetes.gateway_class, "edge");
        assert_eq!(cfg.kubernetes.watch_namespaces, vec!["team-a", "team-b"]);
        assert!(!cfg.kubernetes.leader_election);
    }

    fn route_from_yaml(yaml: &str) -> RouteConfig {
        serde_yaml::from_str(yaml).unwrap()
    }

    #[test]
    fn route_hosts_expand_to_one_route_per_method_and_host() {
        let r = route_from_yaml(
            "id: web\npath: /api/*\nmethods: [GET, POST]\nhosts: [api.acme.dev, '*.acme.dev']\nupstream: web\n",
        );
        let routes = r.to_routes(RouteOrigin::Config).unwrap();
        assert_eq!(routes.len(), 4);
        assert!(routes
            .iter()
            .all(|x| x.id.as_deref() == Some("web") && x.origin == RouteOrigin::Config));

        let mut pairs: Vec<(String, Option<String>)> = routes
            .iter()
            .map(|x| (x.method.to_string(), x.host.pattern()))
            .collect();
        pairs.sort();
        assert_eq!(
            pairs,
            vec![
                ("GET".to_string(), Some("*.acme.dev".to_string())),
                ("GET".to_string(), Some("api.acme.dev".to_string())),
                ("POST".to_string(), Some("*.acme.dev".to_string())),
                ("POST".to_string(), Some("api.acme.dev".to_string())),
            ]
        );
    }

    #[test]
    fn route_hosts_are_normalized_and_deduplicated() {
        let r = route_from_yaml(
            "path: /x\nmethods: [GET]\nhosts: [API.Acme.Dev, 'api.acme.dev.', ' api.acme.dev ']\nupstream: web\n",
        );
        let routes = r.to_routes(RouteOrigin::Config).unwrap();
        assert_eq!(routes.len(), 1);
        assert_eq!(routes[0].host, HostMatch::Exact("api.acme.dev".to_string()));
        assert_eq!(routes[0].id, None, "no id in config means no route id");
    }

    #[test]
    fn empty_methods_mean_all_methods() {
        let r = route_from_yaml("path: /x\nmethods: []\nupstream: web\n");
        let routes = r.to_routes(RouteOrigin::Config).unwrap();
        assert_eq!(routes.len(), ALL_METHODS.len());
        let methods: Vec<String> = routes.iter().map(|x| x.method.to_string()).collect();
        assert_eq!(methods, ALL_METHODS.map(String::from).to_vec());

        // An absent `methods` key behaves the same as an empty list.
        let absent = route_from_yaml("path: /x\nupstream: web\n");
        assert_eq!(
            absent.effective_methods(),
            ALL_METHODS.map(String::from).to_vec()
        );
    }

    #[test]
    fn effective_methods_are_uppercased_and_deduplicated() {
        let r = route_from_yaml("path: /x\nmethods: [GET, get, post, GET, Post]\nupstream: web\n");
        assert_eq!(r.effective_methods(), vec!["GET", "POST"]);
        // The duplicates would otherwise collide in the router.
        let router = octopus_router::Router::new();
        for route in r.to_routes(RouteOrigin::Config).unwrap() {
            router.add_route(route).unwrap();
        }
        assert_eq!(router.total_route_count(), 2);
    }

    #[test]
    fn empty_hosts_mean_any_host() {
        let r = route_from_yaml("path: /x\nmethods: [GET, POST]\nupstream: web\n");
        assert!(r.hosts.is_empty());
        let routes = r.to_routes(RouteOrigin::Config).unwrap();
        assert_eq!(routes.len(), 2);
        assert!(routes.iter().all(|x| x.host == HostMatch::Any));
    }

    #[test]
    fn to_routes_rejects_bad_hosts_and_methods() {
        let bad_host = route_from_yaml("path: /x\nhosts: ['api.*.dev']\nupstream: web\n");
        let err = bad_host.to_routes(RouteOrigin::Config).unwrap_err();
        assert!(err.to_string().contains("api.*.dev"), "{err}");

        let bad_method = route_from_yaml("path: /x\nmethods: ['G T']\nupstream: web\n");
        let err = bad_method.to_routes(RouteOrigin::Config).unwrap_err();
        assert!(err.to_string().contains("G T"), "{err}");
    }

    #[test]
    fn to_routes_carries_every_route_field() {
        let r = route_from_yaml(
            r#"
id: billing
path: /billing/*
methods: [GET]
hosts: [api.acme.dev]
upstream: billing-svc
priority: 7
strip_prefix: /billing
add_prefix: /v1
auth_provider: corp
skip_auth: true
require_roles: [admin]
require_scopes: [billing:read]
authz_rule: "user.admin"
timeout: 3s
rate_limit:
  requests_per_window: 10
  window_size: 1m
cors:
  allowed_origins: ["https://acme.dev"]
  allowed_methods: [GET]
  allowed_headers: [x-acme]
  allow_credentials: true
  max_age: 600
path_mode: passthrough
upstream_origin: https://billing.example.com:443
"#,
        );
        let routes = r.to_routes(RouteOrigin::Admin).unwrap();
        assert_eq!(routes.len(), 1);
        let route = &routes[0];
        assert_eq!(route.id.as_deref(), Some("billing"));
        assert_eq!(route.origin, RouteOrigin::Admin);
        assert_eq!(route.method, http::Method::GET);
        assert_eq!(route.host, HostMatch::Exact("api.acme.dev".to_string()));
        assert_eq!(route.path, "/billing/*");
        assert_eq!(route.upstream_name, "billing-svc");
        assert_eq!(route.priority, 7);
        assert_eq!(route.strip_prefix.as_deref(), Some("/billing"));
        assert_eq!(route.add_prefix.as_deref(), Some("/v1"));
        assert_eq!(route.auth_provider.as_deref(), Some("corp"));
        assert!(route.skip_auth);
        assert_eq!(route.require_roles, vec!["admin"]);
        assert_eq!(route.require_scopes, vec!["billing:read"]);
        assert_eq!(route.authz_rule.as_deref(), Some("user.admin"));
        assert_eq!(route.timeout, Some(Duration::from_secs(3)));
        assert_eq!(route.rate_limit, Some((10, Duration::from_secs(60))));
        let cors = route.cors.as_ref().expect("cors override");
        assert_eq!(cors.allowed_origins, vec!["https://acme.dev"]);
        assert_eq!(cors.allowed_methods, vec!["GET"]);
        assert_eq!(cors.allowed_headers, vec!["x-acme"]);
        assert!(cors.allow_credentials);
        assert_eq!(cors.max_age, 600);
        let proxy = route.proxy.as_ref().expect("proxy spec");
        assert_eq!(proxy.path_mode, octopus_router::PathMode::Passthrough);
        assert!(proxy.origin.is_some());
    }

    #[test]
    fn wildcard_host_skips_apex_and_star_path_skips_bare_prefix() {
        let r = route_from_yaml(
            "path: /billing/*\nmethods: [GET]\nhosts: ['*.acme.dev']\nupstream: billing\n",
        );
        let router = octopus_router::Router::new();
        for route in r.to_routes(RouteOrigin::Config).unwrap() {
            router.add_route(route).unwrap();
        }
        let get = http::Method::GET;
        assert!(router.match_route("a.acme.dev", &get, "/billing/x").is_ok());
        assert!(
            router.match_route("acme.dev", &get, "/billing/x").is_err(),
            "*.acme.dev must not match the apex"
        );
        assert!(
            router.match_route("a.acme.dev", &get, "/billing").is_err(),
            "/billing/* must not match /billing"
        );
    }
}
