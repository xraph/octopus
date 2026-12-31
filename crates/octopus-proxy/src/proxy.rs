//! HTTP proxy implementation with zero-copy streaming

use crate::body::{full_body, StreamingBody};
use crate::client::{Body, HttpClient};
use crate::pool::ConnectionPool;
use crate::retry::{RetryContext, RetryPolicy};
use bytes::Bytes;
use http::{Request, Response, Uri};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use octopus_core::{Error, Result, UpstreamInstance};
use octopus_health::circuit_breaker::{CircuitBreaker, CircuitBreakerConfig, CircuitBreakerPermit};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::sleep;
use tracing::{debug, instrument, warn};

/// Proxy configuration
#[derive(Debug, Clone)]
pub struct ProxyConfig {
    /// Whether to preserve the Host header
    pub preserve_host: bool,

    /// Whether to add X-Forwarded-* headers
    pub add_forwarded_headers: bool,

    /// Custom headers to add to upstream requests
    pub upstream_headers: Vec<(String, String)>,

    /// Enable circuit breaker
    pub enable_circuit_breaker: bool,

    /// Enable retry logic
    pub enable_retry: bool,
}

impl Default for ProxyConfig {
    fn default() -> Self {
        Self {
            preserve_host: false,
            add_forwarded_headers: true,
            upstream_headers: Vec::new(),
            enable_circuit_breaker: true,
            enable_retry: true,
        }
    }
}

/// Leave to send one request to the instance it was given for, from
/// [`HttpProxy::admit`].
///
/// The `*_admitted` methods of [`HttpProxy`] take it and record how the
/// request went. Dropping it, before or while the request is sent, records
/// nothing and lets another request probe a half-open circuit.
#[derive(Debug)]
#[must_use = "dropping an admission gives it back"]
pub struct Admission {
    /// `None` with the circuit breaker turned off.
    permit: Option<CircuitBreakerPermit>,
}

impl Admission {
    fn success(self) {
        if let Some(permit) = self.permit {
            permit.success();
        }
    }

    fn failure(self) {
        if let Some(permit) = self.permit {
            permit.failure();
        }
    }
}

/// HTTP proxy with zero-copy body streaming, retry logic, and circuit breaker
#[derive(Clone)]
pub struct HttpProxy {
    client: HttpClient,
    config: ProxyConfig,
    circuit_breaker: Arc<CircuitBreaker>,
    retry_policy: Arc<RetryPolicy>,
}

impl HttpProxy {
    /// Create a new HTTP proxy
    pub fn new(client: HttpClient, config: ProxyConfig) -> Self {
        Self {
            client,
            config,
            circuit_breaker: Arc::new(CircuitBreaker::new(CircuitBreakerConfig::default())),
            retry_policy: Arc::new(RetryPolicy::default()),
        }
    }

    /// Create a new HTTP proxy with default config
    pub fn with_client(client: HttpClient) -> Self {
        Self {
            client,
            config: ProxyConfig::default(),
            circuit_breaker: Arc::new(CircuitBreaker::new(CircuitBreakerConfig::default())),
            retry_policy: Arc::new(RetryPolicy::default()),
        }
    }

    /// Create a new HTTP proxy with connection pool
    pub fn with_pool(pool: Arc<ConnectionPool>, config: ProxyConfig) -> Self {
        let client = HttpClient::with_pool(pool);
        Self {
            client,
            config,
            circuit_breaker: Arc::new(CircuitBreaker::new(CircuitBreakerConfig::default())),
            retry_policy: Arc::new(RetryPolicy::default()),
        }
    }

    /// Create a new HTTP proxy with full configuration
    pub fn with_full_config(
        client: HttpClient,
        config: ProxyConfig,
        circuit_breaker: Arc<CircuitBreaker>,
        retry_policy: Arc<RetryPolicy>,
    ) -> Self {
        Self {
            client,
            config,
            circuit_breaker,
            retry_policy,
        }
    }

    /// Set circuit breaker
    pub fn with_circuit_breaker(mut self, circuit_breaker: Arc<CircuitBreaker>) -> Self {
        self.circuit_breaker = circuit_breaker;
        self
    }

    /// Set retry policy
    pub fn with_retry_policy(mut self, retry_policy: Arc<RetryPolicy>) -> Self {
        self.retry_policy = retry_policy;
        self
    }

    /// Whether [`admit`](Self::admit) would let a request to `upstream`
    /// through now. Takes nothing: another request may get there first.
    pub fn is_available(&self, upstream: &UpstreamInstance) -> bool {
        !self.config.enable_circuit_breaker || self.circuit_breaker.is_available(&upstream.id)
    }

    /// Ask the circuit breaker of `upstream` to let one request through.
    /// `None` means it refuses, and another instance may still accept.
    pub fn admit(&self, upstream: &UpstreamInstance) -> Option<Admission> {
        let permit = if self.config.enable_circuit_breaker {
            Some(self.circuit_breaker.try_acquire(&upstream.id)?)
        } else {
            None
        };
        Some(Admission { permit })
    }

    /// [`admit`](Self::admit) for a caller with no other instance to try.
    fn admit_or_reject(&self, upstream: &UpstreamInstance) -> Result<Admission> {
        self.admit(upstream).ok_or_else(|| {
            warn!(upstream = %upstream.id, "Circuit breaker is OPEN, rejecting request");
            Error::CircuitBreakerOpen(upstream.id.clone())
        })
    }

    /// Proxy a request to an upstream instance with resilience (circuit breaker only)
    ///
    /// Note: Retry logic is currently disabled due to request body cloning limitations.
    /// In production, implement request buffering for idempotent retries.
    pub async fn proxy_resilient(
        &self,
        req: Request<Body>,
        upstream: &UpstreamInstance,
    ) -> Result<Response<Incoming>> {
        let admission = self.admit_or_reject(upstream)?;
        self.proxy_resilient_admitted(req, upstream, admission)
            .await
    }

    /// [`proxy_resilient`](Self::proxy_resilient) for a request that `upstream`
    /// has already [admitted](Self::admit).
    #[instrument(name = "proxy_resilient", skip(self, req, admission), fields(upstream = %upstream.id))]
    pub async fn proxy_resilient_admitted(
        &self,
        req: Request<Body>,
        upstream: &UpstreamInstance,
        admission: Admission,
    ) -> Result<Response<Incoming>> {
        let result = self.proxy(req, upstream).await;

        match &result {
            Ok(_) => admission.success(),
            Err(_) => admission.failure(),
        }

        result
    }

    /// Proxy a request to an upstream instance (zero-copy streaming, no resilience)
    #[instrument(skip(self, req), fields(upstream = %upstream.id))]
    pub async fn proxy(
        &self,
        mut req: Request<Body>,
        upstream: &UpstreamInstance,
    ) -> Result<Response<Incoming>> {
        // Build upstream URI
        let upstream_uri = self.build_upstream_uri(&req, upstream)?;

        debug!(
            method = %req.method(),
            uri = %upstream_uri,
            "Proxying request to upstream"
        );

        // Update request URI
        *req.uri_mut() = upstream_uri;

        // Transform headers
        self.transform_headers(&mut req, upstream)?;

        // Send request and stream response directly (zero-copy)
        let response = self.client.send(req, upstream).await?;

        debug!(
            status = response.status().as_u16(),
            "Received response from upstream"
        );

        Ok(response)
    }

    /// Proxy a request and collect body (for backward compatibility)
    ///
    /// Note: This buffers the entire response body in memory.
    /// Use `proxy()` for zero-copy streaming whenever possible.
    #[instrument(skip(self, req), fields(upstream = %upstream.id))]
    pub async fn proxy_buffered(
        &self,
        req: Request<Body>,
        upstream: &UpstreamInstance,
    ) -> Result<Response<Full<Bytes>>> {
        use http_body_util::BodyExt;

        // Get streaming response
        let response = self.proxy(req, upstream).await?;

        // Collect body into bytes
        let (parts, body) = response.into_parts();
        let body_bytes = body
            .collect()
            .await
            .map_err(|e| Error::UpstreamConnection(e.to_string()))?
            .to_bytes();

        Ok(Response::from_parts(parts, Full::new(body_bytes)))
    }

    /// Proxy a pre-buffered request with retry logic and circuit breaker,
    /// bounded per attempt by the client's default timeout.
    ///
    /// See [`proxy_with_retry_timeout`](Self::proxy_with_retry_timeout).
    pub async fn proxy_with_retry(
        &self,
        req: Request<Full<Bytes>>,
        upstream: &UpstreamInstance,
    ) -> Result<Response<Full<Bytes>>> {
        self.proxy_with_retry_timeout(req, upstream, None).await
    }

    /// Proxy a pre-buffered request with retry logic and circuit breaker
    ///
    /// Takes a `Request<Full<Bytes>>` whose body is cheap to clone (Bytes is
    /// reference-counted), so we can rebuild the request on each retry attempt.
    /// Returns a fully buffered `Response<Full<Bytes>>`.
    ///
    /// Each attempt is bounded by `timeout`, or the client's default timeout
    /// (`gateway.request_timeout`) when `None`.
    ///
    /// This is the only path that retries: a streamed body
    /// ([`proxy_streaming`](Self::proxy_streaming)) is sent once.
    pub async fn proxy_with_retry_timeout(
        &self,
        req: Request<Full<Bytes>>,
        upstream: &UpstreamInstance,
        timeout: Option<Duration>,
    ) -> Result<Response<Full<Bytes>>> {
        let response = self
            .proxy_with_retry_unbuffered(req, upstream, timeout)
            .await?;
        collect_response(response).await
    }

    /// [`proxy_with_retry_timeout`](Self::proxy_with_retry_timeout) without
    /// reading the response body: the final attempt's response comes back
    /// with the upstream's body still unread, for the caller to stream to the
    /// client or collect. A retried attempt's body is dropped unread.
    ///
    /// The circuit breaker records the outcome when the response head
    /// arrives; a body that fails afterwards does not count against the
    /// upstream.
    pub async fn proxy_with_retry_unbuffered(
        &self,
        req: Request<Full<Bytes>>,
        upstream: &UpstreamInstance,
        timeout: Option<Duration>,
    ) -> Result<Response<Incoming>> {
        let admission = self.admit_or_reject(upstream)?;
        self.proxy_with_retry_admitted(req, upstream, timeout, admission)
            .await
    }

    /// [`proxy_with_retry_unbuffered`](Self::proxy_with_retry_unbuffered) for
    /// a request that `upstream` has already [admitted](Self::admit).
    #[instrument(name = "proxy_with_retry_unbuffered", skip(self, req, admission), fields(upstream = %upstream.id))]
    pub async fn proxy_with_retry_admitted(
        &self,
        req: Request<Full<Bytes>>,
        upstream: &UpstreamInstance,
        timeout: Option<Duration>,
        admission: Admission,
    ) -> Result<Response<Incoming>> {
        let timeout = timeout.unwrap_or_else(|| self.client.timeout());

        // Save request parts for cloning across attempts
        let (parts, body) = req.into_parts();
        let method = parts.method.clone();
        let original_uri = parts.uri.clone();
        let headers = parts.headers.clone();
        let version = parts.version;
        let body_bytes = body
            .collect()
            .await
            .map_err(|e| Error::Internal(format!("Failed to read request body: {e}")))?
            .to_bytes();

        // Build upstream URI once
        // We need a temporary request to call build_upstream_uri
        let tmp_req = Request::builder()
            .method(method.clone())
            .uri(original_uri.clone())
            .body(Full::new(body_bytes.clone()))
            .map_err(|e| Error::Internal(format!("Failed to build request: {e}")))?;
        let upstream_uri = self.build_upstream_uri_from_full(&tmp_req, upstream)?;

        let max_total_attempts = if self.config.enable_retry {
            self.retry_policy.max_attempts + 1
        } else {
            1
        };
        let mut retry_ctx = RetryContext::new();

        for attempt in 0..max_total_attempts {
            // Build request from saved parts
            let mut new_req = Request::builder()
                .method(method.clone())
                .uri(upstream_uri.clone())
                .version(version)
                .body(Full::new(body_bytes.clone()))
                .map_err(|e| Error::Internal(format!("Failed to build retry request: {e}")))?;

            // Copy original headers
            *new_req.headers_mut() = headers.clone();

            // Transform headers for upstream
            self.transform_headers_full(&mut new_req, upstream)?;

            debug!(
                attempt = attempt,
                method = %method,
                uri = %upstream_uri,
                "Sending request to upstream (attempt {})",
                attempt + 1
            );

            // Send request
            let send_result = self
                .client
                .send_body(new_req.map(full_body), upstream, timeout)
                .await;

            // Process result
            match send_result {
                Ok(response) => {
                    let status = response.status();
                    retry_ctx.record_status(status);

                    // Check if retryable
                    let is_retryable = self.config.enable_retry
                        && attempt < max_total_attempts - 1
                        && self.retry_policy.is_status_retryable(status)
                        && self.retry_policy.is_method_retryable(&method);

                    if is_retryable {
                        warn!(
                            status = status.as_u16(),
                            attempt = attempt + 1,
                            max = max_total_attempts,
                            "Retryable status code, will retry"
                        );
                        retry_ctx.record_attempt();
                        // This attempt's body is never sent on: drop it unread.
                        drop(response);

                        let backoff = self.retry_policy.calculate_backoff(attempt);
                        sleep(backoff).await;
                        continue;
                    }

                    // Success or non-retryable status
                    debug!(status = status.as_u16(), "Received response from upstream");

                    admission.success();
                    return Ok(response);
                }
                Err(e) => {
                    let is_retryable = self.config.enable_retry
                        && attempt < max_total_attempts - 1
                        && self.retry_policy.is_error_retryable(&e);

                    if is_retryable {
                        warn!(
                            error = %e,
                            attempt = attempt + 1,
                            max = max_total_attempts,
                            "Retryable error, will retry"
                        );
                        retry_ctx.record_attempt();
                        retry_ctx.record_error(e);

                        let backoff = self.retry_policy.calculate_backoff(attempt);
                        sleep(backoff).await;
                        continue;
                    }

                    // Non-retryable error
                    admission.failure();
                    return Err(e);
                }
            }
        }

        // Unreachable: the last attempt is never retryable, so the loop
        // always returns from inside. Kept for a zero-attempt policy.
        Err(Error::Internal(
            "Retry loop completed with no result".to_string(),
        ))
    }

    /// Proxy a request whose body is streamed to the upstream as it arrives.
    ///
    /// The body is forwarded once: there is **no retry**, because the bytes
    /// already sent cannot be replayed. (A request handed back unsent by a
    /// closed pooled connection still goes out on another connection; see
    /// [`HttpClient::send_body`].) The attempt, including the whole upload, is
    /// bounded by `timeout`, or the client's default timeout when `None`.
    ///
    /// When the stream fails on the client's side (the body passed
    /// `max_body_size`, or the client went away), the error is returned
    /// without counting against the upstream's circuit breaker; the body's
    /// [`StreamProgress`](crate::body::StreamProgress) tells the caller which.
    pub async fn proxy_streaming(
        &self,
        req: Request<StreamingBody>,
        upstream: &UpstreamInstance,
        timeout: Option<Duration>,
    ) -> Result<Response<Full<Bytes>>> {
        let response = self
            .proxy_streaming_unbuffered(req, upstream, timeout)
            .await?;
        collect_response(response).await
    }

    /// [`proxy_streaming`](Self::proxy_streaming) without reading the
    /// response body: it comes back unread, for the caller to stream to the
    /// client or collect.
    ///
    /// The circuit breaker records the outcome when the response head
    /// arrives, as for [`proxy_with_retry_unbuffered`](Self::proxy_with_retry_unbuffered).
    pub async fn proxy_streaming_unbuffered(
        &self,
        req: Request<StreamingBody>,
        upstream: &UpstreamInstance,
        timeout: Option<Duration>,
    ) -> Result<Response<Incoming>> {
        let admission = self.admit_or_reject(upstream)?;
        self.proxy_streaming_admitted(req, upstream, timeout, admission)
            .await
    }

    /// [`proxy_streaming_unbuffered`](Self::proxy_streaming_unbuffered) for a
    /// request that `upstream` has already [admitted](Self::admit).
    #[instrument(name = "proxy_streaming_unbuffered", skip(self, req, admission), fields(upstream = %upstream.id))]
    pub async fn proxy_streaming_admitted(
        &self,
        req: Request<StreamingBody>,
        upstream: &UpstreamInstance,
        timeout: Option<Duration>,
        admission: Admission,
    ) -> Result<Response<Incoming>> {
        let timeout = timeout.unwrap_or_else(|| self.client.timeout());
        let progress = req.body().progress();
        let mut req = req;
        *req.uri_mut() = self.upstream_uri_for(&req, upstream)?;
        self.apply_upstream_headers(&mut req, upstream)?;

        debug!(
            method = %req.method(),
            uri = %req.uri(),
            timeout_ms = timeout.as_millis(),
            "Streaming request body to upstream (single attempt, no retry)"
        );

        let result = self
            .client
            .send_body(
                req.map(StreamingBody::into_upstream_body),
                upstream,
                timeout,
            )
            .await;

        match &result {
            Ok(_) => admission.success(),
            // A body the client broke off, or one over the size limit, says
            // nothing about the upstream's health.
            Err(_) if progress.outcome().is_client_side_failure() => drop(admission),
            Err(_) => admission.failure(),
        }

        result
    }

    /// Build the upstream URI
    fn build_upstream_uri(&self, req: &Request<Body>, upstream: &UpstreamInstance) -> Result<Uri> {
        let path_and_query = req
            .uri()
            .path_and_query()
            .map(|pq| pq.as_str())
            .unwrap_or("/");

        let upstream_uri = format!(
            "http://{}:{}{}",
            upstream.address, upstream.port, path_and_query
        );

        upstream_uri
            .parse()
            .map_err(|e| Error::UpstreamConnection(format!("Invalid upstream URI: {e}")))
    }

    /// Transform request headers
    fn transform_headers(
        &self,
        req: &mut Request<Body>,
        upstream: &UpstreamInstance,
    ) -> Result<()> {
        let headers = req.headers_mut();

        // Update Host header if not preserving
        if !self.config.preserve_host {
            let host = format!("{}:{}", upstream.address, upstream.port);
            headers.insert(
                http::header::HOST,
                host.parse()
                    .map_err(|e| Error::InvalidRequest(format!("Invalid host: {e}")))?,
            );
        }

        // Add X-Forwarded-* headers
        if self.config.add_forwarded_headers {
            // X-Forwarded-Proto
            headers.insert(
                http::HeaderName::from_static("x-forwarded-proto"),
                http::HeaderValue::from_static("http"),
            );

            // TODO: Add X-Forwarded-For when client IP is available
            // TODO: Add X-Forwarded-Host
        }

        // Add custom headers
        for (name, value) in &self.config.upstream_headers {
            headers.insert(
                http::HeaderName::from_bytes(name.as_bytes())
                    .map_err(|e| Error::InvalidRequest(format!("Invalid header name: {e}")))?,
                http::HeaderValue::from_str(value)
                    .map_err(|e| Error::InvalidRequest(format!("Invalid header value: {e}")))?,
            );
        }

        Ok(())
    }

    /// Build the upstream URI from a Full<Bytes> request
    fn build_upstream_uri_from_full(
        &self,
        req: &Request<Full<Bytes>>,
        upstream: &UpstreamInstance,
    ) -> Result<Uri> {
        self.upstream_uri_for(req, upstream)
    }

    /// Transform request headers for a Full<Bytes> request
    fn transform_headers_full(
        &self,
        req: &mut Request<Full<Bytes>>,
        upstream: &UpstreamInstance,
    ) -> Result<()> {
        self.apply_upstream_headers(req, upstream)
    }

    /// Build the upstream URI for a request with any body type.
    fn upstream_uri_for<B>(&self, req: &Request<B>, upstream: &UpstreamInstance) -> Result<Uri> {
        let path_and_query = req
            .uri()
            .path_and_query()
            .map(|pq| pq.as_str())
            .unwrap_or("/");

        let upstream_uri = format!(
            "http://{}:{}{}",
            upstream.address, upstream.port, path_and_query
        );

        upstream_uri
            .parse()
            .map_err(|e| Error::UpstreamConnection(format!("Invalid upstream URI: {e}")))
    }

    /// Apply the upstream request headers (Host, X-Forwarded-Proto, custom
    /// headers) to a request with any body type.
    fn apply_upstream_headers<B>(
        &self,
        req: &mut Request<B>,
        upstream: &UpstreamInstance,
    ) -> Result<()> {
        let headers = req.headers_mut();

        if !self.config.preserve_host {
            let host = format!("{}:{}", upstream.address, upstream.port);
            headers.insert(
                http::header::HOST,
                host.parse()
                    .map_err(|e| Error::InvalidRequest(format!("Invalid host: {e}")))?,
            );
        }

        if self.config.add_forwarded_headers {
            headers.insert(
                http::HeaderName::from_static("x-forwarded-proto"),
                http::HeaderValue::from_static("http"),
            );
        }

        for (name, value) in &self.config.upstream_headers {
            headers.insert(
                http::HeaderName::from_bytes(name.as_bytes())
                    .map_err(|e| Error::InvalidRequest(format!("Invalid header name: {e}")))?,
                http::HeaderValue::from_str(value)
                    .map_err(|e| Error::InvalidRequest(format!("Invalid header value: {e}")))?,
            );
        }

        Ok(())
    }

    /// Get reference to the HTTP client
    pub fn client(&self) -> &HttpClient {
        &self.client
    }

    /// Get proxy configuration
    pub fn config(&self) -> &ProxyConfig {
        &self.config
    }

    /// Get circuit breaker
    pub fn circuit_breaker(&self) -> &Arc<CircuitBreaker> {
        &self.circuit_breaker
    }

    /// Get retry policy
    pub fn retry_policy(&self) -> &Arc<RetryPolicy> {
        &self.retry_policy
    }
}

impl std::fmt::Debug for HttpProxy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpProxy")
            .field("client", &self.client)
            .field("config", &self.config)
            .field("circuit_breaker", &"CircuitBreaker{...}")
            .field("retry_policy", &self.retry_policy)
            .finish()
    }
}

/// Read an upstream response body into memory.
async fn collect_response(response: Response<Incoming>) -> Result<Response<Full<Bytes>>> {
    let (parts, body) = response.into_parts();
    let bytes = body
        .collect()
        .await
        .map_err(|e| Error::UpstreamConnection(e.to_string()))?
        .to_bytes();
    Ok(Response::from_parts(parts, Full::new(bytes)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pool::PoolConfig;

    #[test]
    fn test_proxy_config() {
        let config = ProxyConfig::default();
        assert!(!config.preserve_host);
        assert!(config.add_forwarded_headers);
    }

    #[tokio::test]
    async fn test_build_upstream_uri() {
        let client = HttpClient::new();
        let proxy = HttpProxy::new(client, ProxyConfig::default());

        let req = Request::builder()
            .uri("/test?foo=bar")
            .body(Full::new(Bytes::new()))
            .unwrap();

        let upstream = UpstreamInstance::new("test", "localhost", 8080);

        let uri = proxy.build_upstream_uri(&req, &upstream).unwrap();
        assert_eq!(uri.to_string(), "http://localhost:8080/test?foo=bar");
    }

    #[tokio::test]
    async fn test_proxy_creation() {
        let pool = Arc::new(ConnectionPool::new(PoolConfig::default()));
        let proxy = HttpProxy::with_pool(pool, ProxyConfig::default());
        assert!(!proxy.config().preserve_host);
    }

    const PATHS: [&str; 3] = ["resilient", "retry", "streaming"];

    /// Send one request to `upstream` through `path`, and return the error it
    /// ends in: these upstreams never answer.
    async fn send(proxy: &HttpProxy, path: &str, upstream: &UpstreamInstance) -> Error {
        let body = Full::new(Bytes::from_static(b"hello"));
        let result = match path {
            "resilient" => proxy.proxy_resilient(Request::new(body), upstream).await,
            "retry" => {
                proxy
                    .proxy_with_retry_unbuffered(Request::new(body), upstream, None)
                    .await
            }
            _ => {
                let body = StreamingBody::new(crate::body::box_body(body), None);
                proxy
                    .proxy_streaming_unbuffered(Request::new(body), upstream, None)
                    .await
            }
        };
        result.unwrap_err()
    }

    fn proxy_with(config: ProxyConfig) -> HttpProxy {
        HttpProxy::new(HttpClient::new(), config)
            .with_retry_policy(Arc::new(RetryPolicy::default().with_max_attempts(0)))
    }

    /// An address nothing listens on.
    async fn unreachable() -> UpstreamInstance {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        UpstreamInstance::new("gone", "127.0.0.1", listener.local_addr().unwrap().port())
    }

    /// A caller that names the instance itself still learns that its circuit
    /// is open.
    #[tokio::test]
    async fn every_path_counts_failures_and_then_refuses() {
        for path in PATHS {
            let proxy = proxy_with(ProxyConfig::default());
            let upstream = unreachable().await;
            for _ in 0..10 {
                assert!(proxy.is_available(&upstream), "{path}");
                let err = send(&proxy, path, &upstream).await;
                assert!(!matches!(err, Error::CircuitBreakerOpen(_)), "{path}");
            }
            assert!(!proxy.is_available(&upstream), "{path}");
            assert!(proxy.admit(&upstream).is_none(), "{path}");
            let err = send(&proxy, path, &upstream).await;
            assert!(
                matches!(err, Error::CircuitBreakerOpen(id) if id == "gone"),
                "{path}"
            );
        }
    }

    #[tokio::test]
    async fn without_a_circuit_breaker_everything_is_admitted() {
        for path in PATHS {
            let proxy = proxy_with(ProxyConfig {
                enable_circuit_breaker: false,
                ..ProxyConfig::default()
            });
            let upstream = unreachable().await;
            for _ in 0..20 {
                assert!(proxy.is_available(&upstream), "{path}");
                let err = send(&proxy, path, &upstream).await;
                assert!(!matches!(err, Error::CircuitBreakerOpen(_)), "{path}");
            }
            proxy.admit(&upstream).unwrap().success();
            assert!(proxy.circuit_breaker().get_metrics("gone").is_none());
        }
    }

    /// The body passes its limit: the client's doing, not the upstream's.
    #[tokio::test]
    async fn a_stream_that_fails_on_the_client_side_records_nothing() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let upstream = UpstreamInstance::new("silent", "127.0.0.1", port);
        let proxy = proxy_with(ProxyConfig::default());
        for _ in 0..12 {
            let body = Full::new(Bytes::from_static(b"hello"));
            let body = StreamingBody::new(crate::body::box_body(body), Some(2));
            proxy
                .proxy_streaming_unbuffered(Request::new(body), &upstream, None)
                .await
                .unwrap_err();
        }
        let metrics = proxy.circuit_breaker().get_metrics("silent").unwrap();
        assert_eq!(metrics.total_count, 0);
    }

    /// Admitted, but not sent: nothing is known about the upstream.
    #[tokio::test]
    async fn a_request_that_cannot_be_sent_records_nothing() {
        let proxy = proxy_with(ProxyConfig::default());
        let upstream = UpstreamInstance::new("bad", "not a host", 80);
        for path in ["retry", "streaming"] {
            send(&proxy, path, &upstream).await;
            let metrics = proxy.circuit_breaker().get_metrics("bad").unwrap();
            assert_eq!(metrics.total_count, 0, "{path}");
        }
    }
}
