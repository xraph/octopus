//! HTTP client for making requests to upstream services using connection pooling

use crate::body::{full_body, UpstreamBody};
use crate::pool::ConnectionPool;
use bytes::Bytes;
use http::{Request, Response};
use http_body_util::Full;
use hyper::body::Incoming;
use octopus_core::{Error, Result, UpstreamInstance};
use std::sync::Arc;
use std::time::Duration;
use tracing::{debug, trace};

/// Body type alias
pub type Body = Full<Bytes>;

/// Connections tried for one request when pooled connections turn out to be
/// closed before the request could be written to them.
pub const MAX_UNSENT_ATTEMPTS: usize = 3;

/// Render an error with its sources, so a body error wrapped by hyper
/// ("error from user's Body stream") keeps its cause in the message.
fn error_chain(e: &(dyn std::error::Error + 'static)) -> String {
    let mut out = e.to_string();
    let mut source = e.source();
    while let Some(s) = source {
        out.push_str(": ");
        out.push_str(&s.to_string());
        source = s.source();
    }
    out
}

/// HTTP client for upstream requests with connection pooling
#[derive(Clone)]
pub struct HttpClient {
    pool: Arc<ConnectionPool>,
    h2_pool: Arc<crate::pool::Http2Pool>,
    timeout: Duration,
}

impl HttpClient {
    /// Create a new HTTP client with default pool
    pub fn new() -> Self {
        Self {
            pool: Arc::new(ConnectionPool::default()),
            h2_pool: Arc::new(crate::pool::Http2Pool::default()),
            timeout: Duration::from_secs(30),
        }
    }

    /// Create a new HTTP client with custom pool
    pub fn with_pool(pool: Arc<ConnectionPool>) -> Self {
        Self {
            pool,
            h2_pool: Arc::new(crate::pool::Http2Pool::default()),
            timeout: Duration::from_secs(30),
        }
    }

    /// Create a new HTTP client with custom timeout
    pub fn with_timeout(timeout: Duration) -> Self {
        Self {
            pool: Arc::new(ConnectionPool::default()),
            h2_pool: Arc::new(crate::pool::Http2Pool::default()),
            timeout,
        }
    }

    /// Create a new HTTP client with custom pool and timeout
    pub fn new_with_config(pool: Arc<ConnectionPool>, timeout: Duration) -> Self {
        Self {
            pool,
            h2_pool: Arc::new(crate::pool::Http2Pool::default()),
            timeout,
        }
    }

    /// Send a buffered request to an upstream instance using a pooled
    /// connection, bounded by the client's default timeout.
    pub async fn send(
        &self,
        req: Request<Body>,
        upstream: &UpstreamInstance,
    ) -> Result<Response<Incoming>> {
        self.send_body(req.map(full_body), upstream, self.timeout)
            .await
    }

    /// Send a request carrying any upstream body, buffered or streamed, using a
    /// pooled connection, bounded by `timeout`.
    ///
    /// The timeout covers getting a connection, writing the request (for a
    /// streamed body, all of it) and receiving the response head; the caller
    /// reads the response body afterwards.
    ///
    /// The request is written at most once. If a pooled connection turns out to
    /// be closed and hyper hands the request back unsent, it goes out on
    /// another connection (up to [`MAX_UNSENT_ATTEMPTS`] connections). That is
    /// safe for a streamed body too, because none of it has been read yet.
    pub async fn send_body(
        &self,
        req: Request<UpstreamBody>,
        upstream: &UpstreamInstance,
        timeout: Duration,
    ) -> Result<Response<Incoming>> {
        trace!(
            upstream = %upstream.id,
            method = %req.method(),
            uri = %req.uri(),
            "Sending request to upstream"
        );

        // The pool speaks HTTP/1.1. A request that arrived over HTTP/2 or
        // HTTP/3 keeps its client-side version in `req`, and hyper's HTTP/1
        // encoder panics on HTTP/3, so the upstream request is always HTTP/1.1
        // (HTTP/1.0 stays as it is).
        let mut req = req;
        if req.version() != http::Version::HTTP_10 {
            *req.version_mut() = http::Version::HTTP_11;
        }

        // HTTP/1.1 carries request trailers only in a chunked body, and hyper
        // writes only the fields the `Trailer` header declares. A request that
        // declares trailers therefore goes out chunked, even when its length
        // is known, so they reach the upstream.
        if req.headers().contains_key(http::header::TRAILER) {
            req.headers_mut().remove(http::header::CONTENT_LENGTH);
            req.headers_mut().insert(
                http::header::TRANSFER_ENCODING,
                http::HeaderValue::from_static("chunked"),
            );
        }

        let exchange = async {
            let mut req = req;
            let mut connections = 0;
            loop {
                connections += 1;
                let mut pooled_conn = self.pool.get_connection(upstream).await?;
                match pooled_conn.sender().try_send_request(req).await {
                    Ok(resp) => {
                        // Return the connection to the pool for reuse.
                        self.pool.return_connection(pooled_conn).await;
                        return Ok(resp);
                    }
                    Err(mut e) => match e.take_message() {
                        Some(unsent) if connections < MAX_UNSENT_ATTEMPTS => {
                            // Nothing was written: drop this connection and try
                            // the request on another one.
                            debug!(
                                upstream = %upstream.id,
                                error = %e.error(),
                                "Pooled connection unusable, request not sent; trying another connection"
                            );
                            req = unsent;
                        }
                        _ => {
                            // The connection is dropped, not returned to the pool.
                            return Err(Error::UpstreamConnection(error_chain(&e.into_error())));
                        }
                    },
                }
            }
        };

        match tokio::time::timeout(timeout, exchange).await {
            Ok(Ok(resp)) => {
                debug!(
                    upstream = %upstream.id,
                    status = resp.status().as_u16(),
                    "Received response from upstream"
                );
                Ok(resp)
            }
            Ok(Err(e)) => {
                debug!(
                    upstream = %upstream.id,
                    error = %e,
                    "Upstream request failed"
                );
                Err(e)
            }
            Err(_) => {
                debug!(
                    upstream = %upstream.id,
                    timeout_ms = timeout.as_millis(),
                    "Request timeout"
                );
                Err(Error::UpstreamTimeout)
            }
        }
    }

    /// Send a request on a connection of its own, for a response that may stay
    /// open for as long as the client does (Server-Sent Events).
    ///
    /// The connection is not pooled and takes none of the upstream's
    /// `max_per_upstream` slots, so open streams cannot starve ordinary
    /// requests. It closes when the response body ends or is dropped.
    ///
    /// The upstream is addressed by `upstream`; `req`'s URI gives the path and
    /// query. `timeout` covers connecting and receiving the response head.
    pub async fn send_dedicated(
        &self,
        req: Request<UpstreamBody>,
        upstream: &UpstreamInstance,
        timeout: Duration,
    ) -> Result<Response<Incoming>> {
        let mut req = req;
        *req.version_mut() = http::Version::HTTP_11;
        // Sent to the origin itself, so in origin form (RFC 9112 section 3.2.1).
        *req.uri_mut() = req
            .uri()
            .path_and_query()
            .cloned()
            .map_or_else(|| http::Uri::from_static("/"), http::Uri::from);
        if !req.headers().contains_key(http::header::HOST) {
            let host = format!("{}:{}", upstream.address, upstream.port);
            req.headers_mut().insert(
                http::header::HOST,
                host.parse()
                    .map_err(|e| Error::InvalidRequest(format!("Invalid host: {e}")))?,
            );
        }

        let exchange = async {
            let mut sender = crate::pool::open_connection(upstream, timeout).await?;
            sender
                .send_request(req)
                .await
                .map_err(|e| Error::UpstreamConnection(error_chain(&e)))
        };
        tokio::time::timeout(timeout, exchange)
            .await
            .map_err(|_| Error::UpstreamTimeout)?
    }

    /// Send a request via HTTP/2 (for gRPC and HTTP/2 upstreams)
    pub async fn send_h2(
        &self,
        req: Request<Body>,
        upstream: &UpstreamInstance,
    ) -> Result<Response<Incoming>> {
        self.send_h2_body(req.map(full_body), upstream).await
    }

    /// Send a request with any body over a pooled HTTP/2 connection (gRPC).
    ///
    /// The body is sent as the connection polls it, so a streamed body (a
    /// client-streaming or bidirectional RPC) goes out message by message
    /// while the response streams back. Returns once the response head
    /// arrives, bounded by the client's timeout.
    pub async fn send_h2_body(
        &self,
        req: Request<UpstreamBody>,
        upstream: &UpstreamInstance,
    ) -> Result<Response<Incoming>> {
        trace!(
            upstream = %upstream.id,
            method = %req.method(),
            uri = %req.uri(),
            "Sending HTTP/2 request to upstream"
        );

        let mut sender = self.h2_pool.get_sender(upstream).await?;

        let result = tokio::time::timeout(self.timeout, sender.send_request(req)).await;

        match result {
            Ok(Ok(resp)) => {
                debug!(
                    upstream = %upstream.id,
                    status = resp.status().as_u16(),
                    "Received HTTP/2 response from upstream"
                );
                Ok(resp)
            }
            Ok(Err(e)) => {
                debug!(
                    upstream = %upstream.id,
                    error = %e,
                    "HTTP/2 upstream request failed"
                );
                Err(Error::UpstreamConnection(e.to_string()))
            }
            Err(_) => {
                debug!(
                    upstream = %upstream.id,
                    timeout_secs = self.timeout.as_secs(),
                    "HTTP/2 request timeout"
                );
                Err(Error::UpstreamTimeout)
            }
        }
    }

    /// Get the configured timeout
    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    /// Get reference to the connection pool
    pub fn pool(&self) -> &Arc<ConnectionPool> {
        &self.pool
    }

    /// Get pool statistics for an upstream
    pub fn get_pool_stats(&self, upstream: &UpstreamInstance) -> Option<crate::pool::PoolStats> {
        let key = crate::pool::UpstreamKey::from_instance(upstream);
        self.pool.get_pool_stats(&key)
    }
}

impl Default for HttpClient {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for HttpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpClient")
            .field("timeout", &self.timeout)
            .field("pool_count", &self.pool.pool_count())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_http_client_new() {
        let client = HttpClient::new();
        assert_eq!(client.timeout(), Duration::from_secs(30));
        assert_eq!(client.pool().pool_count(), 0);
    }

    #[tokio::test]
    async fn test_http_client_with_timeout() {
        let client = HttpClient::with_timeout(Duration::from_secs(10));
        assert_eq!(client.timeout(), Duration::from_secs(10));
    }

    #[tokio::test]
    async fn test_http_client_clone() {
        let client = HttpClient::new();
        let cloned = client.clone();
        assert_eq!(client.timeout(), cloned.timeout());
    }
}
