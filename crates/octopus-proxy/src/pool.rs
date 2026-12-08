//! Connection pool for managing upstream connections with real HTTP connection pooling

use dashmap::DashMap;
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use octopus_core::{Error, Result, UpstreamInstance};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::net::TcpStream;
use tokio::sync::{Mutex, Notify, OwnedSemaphorePermit, Semaphore};
use tokio::time::timeout;
use tracing::{debug, info, trace, warn};

use crate::body::UpstreamBody;
use crate::tls::TlsConfig;

/// Cached verify-on TLS config. Building the root store is expensive, so we do
/// it once and clone the cheap `Arc`-backed handle per connection.
static TLS_VERIFY: OnceLock<TlsConfig> = OnceLock::new();

/// Cached verify-off (insecure) TLS config for upstreams with `tls_verify=false`.
static TLS_INSECURE: OnceLock<TlsConfig> = OnceLock::new();

/// Return a shared [`TlsConfig`], building it once per verify mode.
fn shared_tls_config(verify: bool) -> Result<TlsConfig> {
    let cell = if verify { &TLS_VERIFY } else { &TLS_INSECURE };
    if let Some(cfg) = cell.get() {
        return Ok(cfg.clone());
    }
    let built = if verify {
        TlsConfig::new()?
    } else {
        TlsConfig::insecure()?
    };
    // Another thread may have raced us; either way we end up with a usable handle.
    Ok(cell.get_or_init(|| built).clone())
}

/// Drive a freshly handshaked HTTP/1.1 connection in the background. Shared by
/// the plain and TLS paths so both return the same `SendRequest` type.
async fn spawn_http1_handshake<I>(io: TokioIo<I>) -> Result<http1::SendRequest<UpstreamBody>>
where
    I: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin + 'static,
{
    let (sender, conn) = http1::Builder::new()
        .handshake::<_, UpstreamBody>(io)
        .await
        .map_err(|e| Error::UpstreamConnection(format!("HTTP handshake failed: {e}")))?;

    tokio::spawn(async move {
        if let Err(e) = conn.await {
            debug!("Connection error: {}", e);
        }
    });

    Ok(sender)
}

/// Plain (non-TLS) HTTP/1.1 handshake over a raw TCP stream.
async fn handshake_plain(stream: TcpStream) -> Result<http1::SendRequest<UpstreamBody>> {
    spawn_http1_handshake(TokioIo::new(stream)).await
}

/// TLS-wrapped HTTP/1.1 handshake. Performs the rustls handshake against
/// `domain` first, then the HTTP/1.1 handshake over the encrypted stream.
async fn handshake_tls(
    stream: TcpStream,
    domain: &str,
    verify: bool,
) -> Result<http1::SendRequest<UpstreamBody>> {
    let tls_config = shared_tls_config(verify)?;
    let tls_stream = tls_config.connect(stream, domain).await?;
    spawn_http1_handshake(TokioIo::new(tls_stream)).await
}

/// How often a request waiting for a connection slot looks again for a pooled
/// connection that has finished its previous response body.
const IDLE_RECHECK_INTERVAL: Duration = Duration::from_millis(25);

/// Connection pool configuration
#[derive(Debug, Clone)]
pub struct PoolConfig {
    /// Maximum idle connections per upstream
    pub max_idle_per_upstream: usize,

    /// Maximum open connections per upstream instance: connections handed
    /// out for a request plus those pooled, including pooled connections
    /// still finishing a response body. A request that finds none free waits
    /// for one (bounded by its timeout).
    pub max_per_upstream: usize,

    /// Idle connection timeout
    pub idle_timeout: Duration,

    /// Connection timeout
    pub connect_timeout: Duration,

    /// Maximum connection lifetime (retire connections after this)
    pub max_connection_lifetime: Duration,

    /// Maximum uses per connection before retirement
    pub max_connection_uses: u32,

    /// Enable connection health checks before reuse
    pub enable_health_check: bool,
}

impl Default for PoolConfig {
    fn default() -> Self {
        Self {
            max_idle_per_upstream: 32,
            max_per_upstream: 128,
            idle_timeout: Duration::from_secs(90),
            connect_timeout: Duration::from_secs(5),
            max_connection_lifetime: Duration::from_secs(300), // 5 minutes
            max_connection_uses: 100,
            enable_health_check: true,
        }
    }
}

/// Counts a connection as handed out (`active`) for as long as it lives,
/// whether it is returned to the pool or dropped on an error path.
#[derive(Debug)]
struct CheckoutGuard(Arc<AtomicU32>);

impl CheckoutGuard {
    fn new(active: &Arc<AtomicU32>) -> Self {
        active.fetch_add(1, Ordering::Relaxed);
        Self(Arc::clone(active))
    }
}

impl Drop for CheckoutGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// HTTP/1.1 connection wrapper
///
/// A connection from [`ConnectionPool::get_connection`] holds one of its
/// upstream's `max_per_upstream` slots until it is dropped, and counts as
/// active until it is returned or dropped.
#[derive(Debug)]
pub struct PooledConnection {
    sender: http1::SendRequest<UpstreamBody>,
    created_at: Instant,
    last_used: Instant,
    total_uses: u32,
    upstream_key: UpstreamKey,
    /// This connection's slot under `max_per_upstream`.
    permit: Option<OwnedSemaphorePermit>,
    /// Set while the connection is handed out for a request.
    checkout: Option<CheckoutGuard>,
}

impl PooledConnection {
    /// Create a new pooled connection
    pub fn new(sender: http1::SendRequest<UpstreamBody>, upstream_key: UpstreamKey) -> Self {
        let now = Instant::now();
        Self {
            sender,
            created_at: now,
            last_used: now,
            total_uses: 0,
            upstream_key,
            permit: None,
            checkout: None,
        }
    }

    /// Whether the connection is past its idle timeout, lifetime or use
    /// count, and so is retired rather than reused.
    fn is_expired(&self, config: &PoolConfig) -> bool {
        self.last_used.elapsed() > config.idle_timeout
            || self.created_at.elapsed() > config.max_connection_lifetime
            || self.total_uses >= config.max_connection_uses
    }

    /// Whether the connection can be kept in the pool: not expired and not
    /// closed. It may still be finishing a response body; see
    /// [`is_healthy`](Self::is_healthy) for whether it can take a request now.
    fn is_reusable(&self, config: &PoolConfig) -> bool {
        !self.is_expired(config) && !self.sender.is_closed()
    }

    /// Check if connection is still healthy: not expired, and ready to send
    /// a request now (an HTTP/1.1 connection is not ready while the previous
    /// response body is still being read).
    pub fn is_healthy(&self, config: &PoolConfig) -> bool {
        !self.is_expired(config) && self.sender.is_ready()
    }

    /// Mark connection as used
    pub fn mark_used(&mut self) {
        self.last_used = Instant::now();
        self.total_uses += 1;
    }

    /// Get the sender
    pub fn sender(&mut self) -> &mut http1::SendRequest<UpstreamBody> {
        &mut self.sender
    }

    /// Get connection age
    pub fn age(&self) -> Duration {
        self.created_at.elapsed()
    }

    /// Get idle time
    pub fn idle_time(&self) -> Duration {
        self.last_used.elapsed()
    }
}

/// Key for identifying unique upstream targets
#[derive(Debug, Clone, Hash, PartialEq, Eq)]
pub struct UpstreamKey {
    /// Upstream host address
    pub host: String,
    /// Upstream port number
    pub port: u16,
    /// Whether the connection uses TLS (https). Keeps http and https pools
    /// distinct so a plain connection is never reused for a secure target.
    pub tls: bool,
}

impl UpstreamKey {
    /// Create an upstream key from a service instance
    pub fn from_instance(instance: &UpstreamInstance) -> Self {
        Self {
            host: instance.address.clone(),
            port: instance.port,
            tls: instance.is_tls(),
        }
    }
}

/// Per-upstream connection pool
struct UpstreamPool {
    /// Idle connections ready for reuse
    idle_connections: Arc<Mutex<VecDeque<PooledConnection>>>,

    /// Number of connections handed out for a request
    active_count: Arc<AtomicU32>,

    /// One permit per open connection, up to `max_per_upstream`
    connection_limit: Arc<Semaphore>,

    /// Signalled when a connection is returned to the idle queue, waking a
    /// request waiting for a slot so it can take it
    returned: Notify,

    /// Pool metrics
    metrics: PoolMetrics,

    /// Pool configuration
    #[allow(dead_code)]
    config: PoolConfig,
}

impl UpstreamPool {
    fn new(config: PoolConfig) -> Self {
        Self {
            idle_connections: Arc::new(Mutex::new(VecDeque::new())),
            active_count: Arc::new(AtomicU32::new(0)),
            connection_limit: Arc::new(Semaphore::new(config.max_per_upstream)),
            returned: Notify::new(),
            metrics: PoolMetrics::default(),
            config,
        }
    }

    /// Get connection count (idle + active)
    #[allow(dead_code)]
    fn total_connections(&self) -> u32 {
        let idle = self
            .idle_connections
            .try_lock()
            .map(|idle| idle.len() as u32)
            .unwrap_or(0);
        let active = self.active_count.load(Ordering::Relaxed);
        idle + active
    }

    /// Get idle connection count
    #[allow(dead_code)]
    async fn idle_count(&self) -> usize {
        self.idle_connections.lock().await.len()
    }

    /// Get active connection count
    #[allow(dead_code)]
    fn active_count(&self) -> u32 {
        self.active_count.load(Ordering::Relaxed)
    }
}

/// Pool metrics for observability
#[derive(Debug, Default)]
struct PoolMetrics {
    /// Total connections created
    connections_created: AtomicU64,

    /// Total connections reused
    connections_reused: AtomicU64,

    /// Total connections retired
    connections_retired: AtomicU64,

    /// Total connection errors
    connection_errors: AtomicU64,
}

impl PoolMetrics {
    fn record_created(&self) {
        self.connections_created.fetch_add(1, Ordering::Relaxed);
    }

    fn record_reused(&self) {
        self.connections_reused.fetch_add(1, Ordering::Relaxed);
    }

    fn record_retired(&self) {
        self.connections_retired.fetch_add(1, Ordering::Relaxed);
    }

    fn record_error(&self) {
        self.connection_errors.fetch_add(1, Ordering::Relaxed);
    }
}

/// Connection pool for managing upstream connections
pub struct ConnectionPool {
    config: PoolConfig,
    pools: Arc<DashMap<UpstreamKey, Arc<UpstreamPool>>>,
    accepting: Arc<AtomicBool>,
}

impl std::fmt::Debug for ConnectionPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnectionPool")
            .field("config", &self.config)
            .field("accepting", &self.accepting)
            .finish()
    }
}

impl ConnectionPool {
    /// Create a new connection pool
    pub fn new(config: PoolConfig) -> Self {
        let pool = Self {
            config,
            pools: Arc::new(DashMap::new()),
            accepting: Arc::new(AtomicBool::new(true)),
        };

        // Start background cleanup task
        pool.start_cleanup_task();

        pool
    }

    /// Get or create a connection for the upstream
    ///
    /// Hands out a pooled connection that is ready for a request, or opens a
    /// new one if the upstream has fewer than `max_per_upstream` connections.
    /// Otherwise waits until a pooled connection becomes ready or a connection
    /// closes. The wait is not bounded here; callers bound the whole exchange
    /// with their request timeout.
    pub async fn get_connection(&self, instance: &UpstreamInstance) -> Result<PooledConnection> {
        if !self.accepting.load(Ordering::Relaxed) {
            return Err(Error::UpstreamConnection(
                "Pool is shutting down".to_string(),
            ));
        }

        let key = UpstreamKey::from_instance(instance);
        let pool = self.get_or_create_pool(&key);

        loop {
            // A pooled connection already holds its own slot.
            if let Some(mut conn) = self.pop_idle_connection(&pool, &key).await {
                conn.mark_used();
                conn.checkout = Some(CheckoutGuard::new(&pool.active_count));
                pool.metrics.record_reused();

                trace!(
                    upstream = %key.host,
                    port = key.port,
                    age_secs = conn.age().as_secs(),
                    uses = conn.total_uses,
                    "Reusing pooled connection"
                );

                return Ok(conn);
            }

            // Otherwise a new connection needs a free slot. With none free,
            // wait for one to close, for a connection to be returned, or (as
            // a pooled connection finishing a body does not signal) a short
            // interval, then look again.
            let permit = match pool.connection_limit.clone().try_acquire_owned() {
                Ok(permit) => permit,
                Err(tokio::sync::TryAcquireError::Closed) => {
                    return Err(Error::UpstreamConnection(
                        "Connection pool closed".to_string(),
                    ));
                }
                Err(tokio::sync::TryAcquireError::NoPermits) => {
                    trace!(
                        upstream = %key.host,
                        port = key.port,
                        max = self.config.max_per_upstream,
                        "Connection limit reached; waiting for a connection"
                    );
                    tokio::select! {
                        permit = pool.connection_limit.clone().acquire_owned() => permit
                            .map_err(|e| Error::UpstreamConnection(format!("Failed to acquire permit: {e}")))?,
                        () = pool.returned.notified() => continue,
                        () = tokio::time::sleep(IDLE_RECHECK_INTERVAL) => continue,
                    }
                }
            };

            let mut conn = self.create_connection(instance, &key, &pool).await?;
            conn.permit = Some(permit);
            conn.checkout = Some(CheckoutGuard::new(&pool.active_count));
            return Ok(conn);
        }
    }

    /// Return a connection to the pool
    ///
    /// The connection is pooled even if it is still finishing a response
    /// body, and handed out again once that is done. One that is expired or
    /// closed, or that doesn't fit in the idle queue, is dropped, freeing its
    /// slot.
    pub async fn return_connection(&self, mut conn: PooledConnection) {
        let key = conn.upstream_key.clone();
        // No longer handed out, whatever happens to it next.
        conn.checkout = None;

        let Some(pool) = self.pools.get(&key).map(|p| Arc::clone(p.value())) else {
            return;
        };

        if !conn.is_reusable(&self.config) || !self.accepting.load(Ordering::Relaxed) {
            pool.metrics.record_retired();
            debug!(
                upstream = %key.host,
                port = key.port,
                "Connection retired (expired or closed)"
            );
            return;
        }

        let mut idle = pool.idle_connections.lock().await;
        if idle.len() < self.config.max_idle_per_upstream {
            conn.last_used = Instant::now();
            idle.push_back(conn);
            trace!(
                upstream = %key.host,
                port = key.port,
                idle_count = idle.len(),
                "Returned connection to pool"
            );
            drop(idle);
            pool.returned.notify_one();
        } else {
            pool.metrics.record_retired();
            debug!(
                upstream = %key.host,
                port = key.port,
                "Connection retired (pool full)"
            );
        }
    }

    /// Create a new connection to the upstream
    async fn create_connection(
        &self,
        instance: &UpstreamInstance,
        key: &UpstreamKey,
        pool: &UpstreamPool,
    ) -> Result<PooledConnection> {
        let addr = format!("{}:{}", instance.address, instance.port);

        debug!(upstream = %addr, "Creating new connection");

        // Connect with timeout
        let stream = timeout(self.config.connect_timeout, TcpStream::connect(&addr))
            .await
            .map_err(|_| Error::UpstreamTimeout)?
            .map_err(|e| {
                pool.metrics.record_error();
                Error::UpstreamConnection(format!("Failed to connect: {e}"))
            })?;

        // Configure TCP stream
        if let Err(e) = stream.set_nodelay(true) {
            warn!("Failed to set TCP_NODELAY: {}", e);
        }

        // Wrap in TLS for https upstreams; otherwise hand the raw stream to the
        // HTTP/1.1 handshake exactly as before. Both helpers return the same
        // `SendRequest` type so the rest of the path stays single-typed.
        let sender = if instance.is_tls() {
            let domain = instance
                .sni
                .clone()
                .unwrap_or_else(|| instance.address.clone());
            handshake_tls(stream, &domain, instance.tls_verify)
                .await
                .inspect_err(|_| {
                    pool.metrics.record_error();
                })?
        } else {
            handshake_plain(stream).await.inspect_err(|_| {
                pool.metrics.record_error();
            })?
        };

        pool.metrics.record_created();

        info!(
            upstream = %addr,
            total_created = pool.metrics.connections_created.load(Ordering::Relaxed),
            "Created new connection"
        );

        Ok(PooledConnection::new(sender, key.clone()))
    }

    /// Take a pooled connection that is ready for a request. Expired and
    /// closed connections are dropped on the way; ones still finishing a
    /// response body stay pooled.
    async fn pop_idle_connection(
        &self,
        pool: &UpstreamPool,
        key: &UpstreamKey,
    ) -> Option<PooledConnection> {
        let mut idle = pool.idle_connections.lock().await;

        for _ in 0..idle.len() {
            let conn = idle.pop_front()?;
            if !conn.is_reusable(&self.config) {
                pool.metrics.record_retired();
                debug!(
                    upstream = %key.host,
                    port = key.port,
                    "Discarded expired or closed idle connection"
                );
            } else if conn.sender.is_ready() {
                return Some(conn);
            } else {
                // Still reading the previous response body.
                idle.push_back(conn);
            }
        }

        None
    }

    /// Get or create pool for upstream
    fn get_or_create_pool(&self, key: &UpstreamKey) -> Arc<UpstreamPool> {
        self.pools
            .entry(key.clone())
            .or_insert_with(|| Arc::new(UpstreamPool::new(self.config.clone())))
            .clone()
    }

    /// Start background task to clean up stale connections
    fn start_cleanup_task(&self) {
        let pools = self.pools.clone();
        let config = self.config.clone();

        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(30));

            loop {
                interval.tick().await;

                for entry in pools.iter() {
                    let key = entry.key();
                    let pool = entry.value();

                    let mut idle = pool.idle_connections.lock().await;
                    let original_len = idle.len();

                    // Remove expired and closed connections (one still
                    // finishing a response body stays)
                    idle.retain(|conn| {
                        let keep = conn.is_reusable(&config);
                        if !keep {
                            pool.metrics.record_retired();
                        }
                        keep
                    });

                    let removed = original_len - idle.len();
                    if removed > 0 {
                        debug!(
                            upstream = %key.host,
                            port = key.port,
                            removed = removed,
                            remaining = idle.len(),
                            "Cleaned up stale connections"
                        );
                    }
                }
            }
        });
    }

    /// Get pool statistics
    pub fn get_pool_stats(&self, key: &UpstreamKey) -> Option<PoolStats> {
        self.pools.get(key).map(|pool| {
            let idle = pool
                .idle_connections
                .try_lock()
                .map(|idle| idle.len())
                .unwrap_or(0);

            PoolStats {
                idle_connections: idle,
                active_connections: pool.active_count.load(Ordering::Relaxed) as usize,
                total_created: pool.metrics.connections_created.load(Ordering::Relaxed),
                total_reused: pool.metrics.connections_reused.load(Ordering::Relaxed),
                total_retired: pool.metrics.connections_retired.load(Ordering::Relaxed),
                connection_errors: pool.metrics.connection_errors.load(Ordering::Relaxed),
            }
        })
    }

    /// Get total pool count
    pub fn pool_count(&self) -> usize {
        self.pools.len()
    }

    /// Get configuration
    pub fn config(&self) -> &PoolConfig {
        &self.config
    }

    /// Graceful shutdown - drain all connections
    pub async fn graceful_shutdown(&self, timeout_duration: Duration) {
        info!("Starting connection pool graceful shutdown");

        // Stop accepting new connections
        self.accepting.store(false, Ordering::SeqCst);

        let deadline = Instant::now() + timeout_duration;

        // Wait for active connections to finish
        while Instant::now() < deadline {
            let total_active: u32 = self
                .pools
                .iter()
                .map(|entry| entry.value().active_count.load(Ordering::Relaxed))
                .sum();

            if total_active == 0 {
                info!("All connections drained gracefully");
                break;
            }

            debug!(
                active_connections = total_active,
                "Waiting for connections to drain"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        // Close all idle connections
        let mut total_closed = 0;
        for entry in self.pools.iter() {
            let mut idle = entry.value().idle_connections.lock().await;
            total_closed += idle.len();
            idle.clear();
        }

        if total_closed > 0 {
            info!(closed_connections = total_closed, "Closed idle connections");
        }

        // Clear all pools
        self.pools.clear();

        info!("Connection pool shutdown complete");
    }
}

impl Default for ConnectionPool {
    fn default() -> Self {
        Self::new(PoolConfig::default())
    }
}

/// Pool statistics
#[derive(Debug, Clone)]
pub struct PoolStats {
    /// Number of pooled connections, including ones still finishing a
    /// response body before they can be reused
    pub idle_connections: usize,
    /// Number of connections handed out for a request and not yet returned
    pub active_connections: usize,
    /// Total connections created over the pool lifetime
    pub total_created: u64,
    /// Total connections reused from the pool
    pub total_reused: u64,
    /// Total connections retired due to age or errors
    pub total_retired: u64,
    /// Total connection errors encountered
    pub connection_errors: u64,
}

// ============================================================================
// HTTP/2 Connection Pool (for gRPC and HTTP/2 upstreams)
// ============================================================================

/// HTTP/2 connection wrapper — sender is Clone-able for multiplexed streams
#[derive(Clone)]
pub struct Http2Sender {
    sender: hyper::client::conn::http2::SendRequest<UpstreamBody>,
    created_at: Instant,
}

impl std::fmt::Debug for Http2Sender {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Http2Sender")
            .field("age_secs", &self.created_at.elapsed().as_secs())
            .finish()
    }
}

/// HTTP/2 connection pool — one multiplexed connection per upstream
pub struct Http2Pool {
    connections: Arc<DashMap<UpstreamKey, Http2Sender>>,
    config: PoolConfig,
}

impl Http2Pool {
    /// Create a new HTTP/2 pool
    pub fn new(config: PoolConfig) -> Self {
        Self {
            connections: Arc::new(DashMap::new()),
            config,
        }
    }

    /// Get or create an HTTP/2 connection for the upstream
    pub async fn get_sender(
        &self,
        instance: &UpstreamInstance,
    ) -> Result<hyper::client::conn::http2::SendRequest<UpstreamBody>> {
        let key = UpstreamKey::from_instance(instance);

        // Check for existing healthy connection
        if let Some(entry) = self.connections.get(&key) {
            let sender = &entry.value().sender;
            if !sender.is_closed()
                && entry.value().created_at.elapsed() < self.config.max_connection_lifetime
            {
                return Ok(sender.clone());
            }
            // Connection is dead or expired, remove it
            drop(entry);
            self.connections.remove(&key);
        }

        // Create new HTTP/2 connection.
        //
        // NOTE: This path is plain TCP only. HTTP/2 over TLS (h2c excepted)
        // requires ALPN negotiation of the `h2` protocol, which the current
        // `TlsConfig` does not configure. Wiring a TLS handshake here without
        // ALPN would silently send cleartext to a TLS port, so we reject TLS
        // upstreams here loudly. The HTTP/1.1 pool handles external https origins.
        if instance.is_tls() {
            return Err(Error::UpstreamConnection(
                "HTTP/2 over TLS upstreams are not supported (ALPN not configured)".to_string(),
            ));
        }

        let addr = format!("{}:{}", instance.address, instance.port);
        debug!(upstream = %addr, "Creating new HTTP/2 connection");

        let stream = timeout(self.config.connect_timeout, TcpStream::connect(&addr))
            .await
            .map_err(|_| Error::UpstreamTimeout)?
            .map_err(|e| Error::UpstreamConnection(format!("Failed to connect: {e}")))?;

        if let Err(e) = stream.set_nodelay(true) {
            warn!("Failed to set TCP_NODELAY: {}", e);
        }

        let io = TokioIo::new(stream);
        let (sender, conn) =
            hyper::client::conn::http2::Builder::new(hyper_util::rt::TokioExecutor::new())
                .handshake(io)
                .await
                .map_err(|e| Error::UpstreamConnection(format!("HTTP/2 handshake failed: {e}")))?;

        // Spawn connection driver task
        tokio::spawn(async move {
            if let Err(e) = conn.await {
                debug!("HTTP/2 connection error: {}", e);
            }
        });

        let h2_sender = Http2Sender {
            sender: sender.clone(),
            created_at: Instant::now(),
        };

        self.connections.insert(key, h2_sender);
        info!(upstream = %addr, "Created new HTTP/2 connection");

        Ok(sender)
    }

    /// Number of active HTTP/2 connections
    pub fn connection_count(&self) -> usize {
        self.connections.len()
    }
}

impl Default for Http2Pool {
    fn default() -> Self {
        Self::new(PoolConfig::default())
    }
}

impl std::fmt::Debug for Http2Pool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Http2Pool")
            .field("connections", &self.connections.len())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use http_body_util::Full;

    #[test]
    fn test_pool_config() {
        let config = PoolConfig::default();
        assert_eq!(config.max_idle_per_upstream, 32);
        assert_eq!(config.max_per_upstream, 128);
        assert_eq!(config.idle_timeout, Duration::from_secs(90));
    }

    #[test]
    fn test_upstream_key() {
        let instance = UpstreamInstance::new("test-1", "localhost", 8080);
        let key = UpstreamKey::from_instance(&instance);

        assert_eq!(key.host, "localhost");
        assert_eq!(key.port, 8080);
    }

    #[test]
    fn upstream_key_distinguishes_tls() {
        let mut plain = UpstreamInstance::new("a", "h", 443);
        let mut secure = UpstreamInstance::new("a", "h", 443);
        secure.set_tls(true, None, true);
        let kp = UpstreamKey::from_instance(&plain);
        let ks = UpstreamKey::from_instance(&secure);
        assert_ne!(kp, ks);
        let _ = &mut plain;
    }

    #[tokio::test]
    async fn h2_tls_instance_is_rejected() {
        let mut instance = UpstreamInstance::new("tls-upstream", "example.com", 443);
        instance.set_tls(true, None, true);
        let pool = Http2Pool::default();
        let err = pool.get_sender(&instance).await.unwrap_err();
        match err {
            Error::UpstreamConnection(msg) => {
                assert!(msg.contains("ALPN"), "expected ALPN mention in: {msg}");
            }
            other => panic!("expected UpstreamConnection, got {other:?}"),
        }
    }

    // Requires network access to a real https origin — run manually with
    // `cargo test -p octopus-proxy --ignored tls_handshake_real_origin`.
    #[tokio::test]
    #[ignore]
    async fn tls_handshake_real_origin() {
        let mut instance = UpstreamInstance::new("example", "example.com", 443);
        instance.set_tls(true, None, true);

        let pool = ConnectionPool::default();
        let conn = pool
            .get_connection(&instance)
            .await
            .expect("TLS connection to example.com should succeed");
        assert!(conn.sender.is_ready() || !conn.sender.is_closed());
    }

    #[tokio::test]
    async fn test_connection_pool_creation() {
        let pool = ConnectionPool::default();
        assert_eq!(pool.pool_count(), 0);
    }

    // ---- accounting and reuse, against a local HTTP/1.1 upstream ----

    use crate::body::full_body;
    use crate::client::HttpClient;
    use http_body_util::BodyExt;

    /// A keep-alive HTTP/1.1 upstream. `GET /fast` answers 200 with a short
    /// body. `GET /hold` answers 200 and keeps its body open until `release`
    /// fires. The returned counter counts accepted TCP connections.
    async fn upstream(
        release: Arc<Notify>,
    ) -> (UpstreamInstance, Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::AtomicUsize;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepted = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&accepted);
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                counter.fetch_add(1, Ordering::SeqCst);
                let release = Arc::clone(&release);
                tokio::spawn(async move {
                    let service = hyper::service::service_fn(
                        move |req: http::Request<hyper::body::Incoming>| {
                            let release = Arc::clone(&release);
                            async move {
                                let body = if req.uri().path() == "/hold" {
                                    let frames = futures::stream::unfold(
                                        Some(release),
                                        |release| async move {
                                            let release = release?;
                                            release.notified().await;
                                            Some((
                                                Ok::<_, std::convert::Infallible>(
                                                    hyper::body::Frame::data(Bytes::from_static(
                                                        b"held",
                                                    )),
                                                ),
                                                None,
                                            ))
                                        },
                                    );
                                    http_body_util::StreamBody::new(frames).boxed_unsync()
                                } else {
                                    Full::new(Bytes::from_static(b"fast"))
                                        .map_err(|never| match never {})
                                        .boxed_unsync()
                                };
                                Ok::<_, std::convert::Infallible>(http::Response::new(body))
                            }
                        },
                    );
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });
        (
            UpstreamInstance::new("u", addr.ip().to_string(), addr.port()),
            accepted,
        )
    }

    fn get(path: &str) -> http::Request<UpstreamBody> {
        http::Request::get(path)
            .header(http::header::HOST, "upstream.test")
            .body(full_body(Full::new(Bytes::new())))
            .unwrap()
    }

    fn stats(pool: &ConnectionPool, instance: &UpstreamInstance) -> PoolStats {
        pool.get_pool_stats(&UpstreamKey::from_instance(instance))
            .unwrap()
    }

    /// Wait until the pool has a connection ready for a request (hyper marks
    /// an HTTP/1.1 connection ready from its connection task, a moment after
    /// the response body ends).
    async fn settle() {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    /// A connection whose response body was read to the end goes back to
    /// work: it is not retired for being busy when the response head came in.
    #[tokio::test]
    async fn a_connection_is_reused_after_its_response_body_is_read() {
        let (instance, accepted) = upstream(Arc::new(Notify::new())).await;
        let pool = Arc::new(ConnectionPool::default());
        let client = HttpClient::with_pool(Arc::clone(&pool));

        for _ in 0..3 {
            let resp = client
                .send_body(get("/fast"), &instance, Duration::from_secs(5))
                .await
                .unwrap();
            let body = resp.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(&body[..], b"fast");
            settle().await;
        }

        let s = stats(&pool, &instance);
        assert_eq!(accepted.load(Ordering::SeqCst), 1, "one TCP connection");
        assert_eq!(s.total_created, 1);
        assert_eq!(s.total_reused, 2);
        assert_eq!(s.active_connections, 0);
        assert_eq!(s.idle_connections, 1);
    }

    /// A pooled connection still streaming a response body is never handed
    /// out for another request; once its body ends it is reused.
    #[tokio::test]
    async fn a_connection_still_reading_a_body_is_not_handed_out() {
        let release = Arc::new(Notify::new());
        let (instance, accepted) = upstream(Arc::clone(&release)).await;
        let pool = Arc::new(ConnectionPool::default());
        let client = HttpClient::with_pool(Arc::clone(&pool));

        let held = client
            .send_body(get("/hold"), &instance, Duration::from_secs(5))
            .await
            .unwrap();
        // Its connection is pooled but busy: a second request opens another.
        let fast = client
            .send_body(get("/fast"), &instance, Duration::from_secs(5))
            .await
            .unwrap();
        fast.into_body().collect().await.unwrap();
        assert_eq!(accepted.load(Ordering::SeqCst), 2);
        assert_eq!(stats(&pool, &instance).idle_connections, 2);

        release.notify_one();
        let body = held.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&body[..], b"held");
        settle().await;

        // Both connections are free again: two more requests open none.
        for _ in 0..2 {
            let resp = client
                .send_body(get("/fast"), &instance, Duration::from_secs(5))
                .await
                .unwrap();
            resp.into_body().collect().await.unwrap();
        }
        assert_eq!(accepted.load(Ordering::SeqCst), 2);
        assert_eq!(stats(&pool, &instance).active_connections, 0);
    }

    /// A connection dropped on an error path is no longer counted as active.
    #[tokio::test]
    async fn active_count_is_released_when_a_request_fails() {
        // Accepts, then closes every connection without answering.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                drop(stream);
            }
        });
        let instance = UpstreamInstance::new("u", addr.ip().to_string(), addr.port());
        let pool = Arc::new(ConnectionPool::default());
        let client = HttpClient::with_pool(Arc::clone(&pool));

        for _ in 0..3 {
            assert!(client
                .send_body(get("/"), &instance, Duration::from_secs(5))
                .await
                .is_err());
        }
        let s = stats(&pool, &instance);
        assert!(s.total_created >= 1);
        assert_eq!(s.active_connections, 0, "no phantom active connections");
        assert_eq!(s.idle_connections, 0);
    }

    /// `max_per_upstream` bounds open connections: with the one slot taken, a
    /// second request waits, and gets a connection once the first is done.
    #[tokio::test]
    async fn max_per_upstream_limits_open_connections() {
        let release = Arc::new(Notify::new());
        let (instance, accepted) = upstream(Arc::clone(&release)).await;
        let pool = Arc::new(ConnectionPool::new(PoolConfig {
            max_per_upstream: 1,
            ..PoolConfig::default()
        }));
        let client = Arc::new(HttpClient::with_pool(Arc::clone(&pool)));

        // The only connection streams a held body.
        let held = client
            .send_body(get("/hold"), &instance, Duration::from_secs(5))
            .await
            .unwrap();
        let waiting = {
            let client = Arc::clone(&client);
            let instance = instance.clone();
            tokio::spawn(async move {
                client
                    .send_body(get("/fast"), &instance, Duration::from_secs(5))
                    .await
            })
        };
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!waiting.is_finished(), "second request waits for the slot");
        assert_eq!(accepted.load(Ordering::SeqCst), 1);

        // The held body ends; its connection takes the waiting request.
        release.notify_one();
        held.into_body().collect().await.unwrap();
        let resp = tokio::time::timeout(Duration::from_secs(2), waiting)
            .await
            .expect("waiting request proceeds")
            .unwrap()
            .unwrap();
        resp.into_body().collect().await.unwrap();
        assert_eq!(
            accepted.load(Ordering::SeqCst),
            1,
            "the connection was reused"
        );

        // A dropped connection frees its slot for a new one.
        let mut conn = pool.get_connection(&instance).await.unwrap();
        let _ = conn.sender().is_ready();
        drop(conn);
        let conn = tokio::time::timeout(Duration::from_secs(2), pool.get_connection(&instance))
            .await
            .expect("slot freed by the dropped connection")
            .unwrap();
        drop(conn);
        assert_eq!(stats(&pool, &instance).active_connections, 0);
    }

    #[tokio::test]
    async fn test_graceful_shutdown() {
        let pool = ConnectionPool::default();
        pool.graceful_shutdown(Duration::from_secs(5)).await;
        assert!(!pool.accepting.load(Ordering::Relaxed));
    }
}
