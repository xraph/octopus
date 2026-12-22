//! Auth provider registry - manages named auth provider instances with token caching

use async_trait::async_trait;
use dashmap::DashMap;
use sha2::{Digest, Sha256};
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

/// Authenticated principal identity
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Principal {
    /// Unique identifier (user ID, API key name, client cert CN)
    pub id: String,
    /// Display name
    pub name: String,
    /// Assigned roles
    pub roles: Vec<String>,
    /// Granted scopes
    pub scopes: Vec<String>,
    /// Provider that authenticated this principal
    pub provider: String,
    /// Additional attributes
    pub attributes: std::collections::HashMap<String, serde_json::Value>,
}

/// Authentication result
#[derive(Debug, Clone)]
pub enum AuthResult {
    /// Successfully authenticated
    Authenticated(Principal),
    /// No credentials provided
    Unauthenticated,
    /// Credentials provided but invalid
    Failed(String),
}

/// Request data needed for authentication
#[derive(Debug)]
pub struct AuthRequest<'a> {
    /// Request headers
    pub headers: &'a http::HeaderMap,
    /// HTTP method
    pub method: &'a http::Method,
    /// Request URI
    pub uri: &'a http::Uri,
    /// TLS client certificate CN (for mTLS)
    pub tls_client_cn: Option<&'a str>,
}

/// Trait for auth provider implementations
#[async_trait]
pub trait AuthProviderInstance: Send + Sync + fmt::Debug {
    /// Authenticate a request
    async fn authenticate(&self, req: &AuthRequest<'_>) -> anyhow::Result<AuthResult>;
    /// Provider name
    fn name(&self) -> &str;
    /// Provider type (jwt, oidc, api_key, forward_auth, mtls)
    fn provider_type(&self) -> &str;
    /// Everything in `req` that [`authenticate`](Self::authenticate) goes by.
    ///
    /// A successful sign-in is reused, for `auth.token_cache_ttl`, for every
    /// later request with an equal key, without asking the provider. Leaving
    /// out something the answer depends on therefore lets one caller pass as
    /// another. `None`, the default, asks the provider every time.
    fn cache_key(&self, _req: &AuthRequest<'_>) -> Option<CacheKey> {
        None
    }
}

/// What a provider's answer depends on, as a hash: credentials are not kept in
/// the cache. Each part is hashed with its length, so parts cannot run into
/// each other.
#[derive(Debug, Clone, Default)]
pub struct CacheKey(Sha256);

impl CacheKey {
    /// A key with no parts yet
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a part
    #[must_use]
    pub fn part(mut self, part: impl AsRef<[u8]>) -> Self {
        let part = part.as_ref();
        self.0.update((part.len() as u64).to_be_bytes());
        self.0.update(part);
        self
    }

    fn finish(self) -> [u8; 32] {
        self.0.finalize().into()
    }
}

/// How many sign-ins are remembered at most. A `forward_auth` provider has one
/// for each URL a caller requests, so their number needs a limit.
const TOKEN_CACHE_CAPACITY: u64 = 100_000;

/// Registry of named auth providers with token caching
#[derive(Debug)]
pub struct AuthProviderRegistry {
    providers: DashMap<String, Arc<dyn AuthProviderInstance>>,
    default_provider: Option<String>,
    /// Successful sign-ins; `None` when the TTL is zero.
    token_cache: Option<moka::sync::Cache<[u8; 32], Principal>>,
}

impl AuthProviderRegistry {
    /// Create a new registry
    #[must_use]
    pub fn new(default_provider: Option<String>, cache_ttl: Duration) -> Self {
        Self {
            providers: DashMap::new(),
            default_provider,
            token_cache: (!cache_ttl.is_zero()).then(|| {
                moka::sync::Cache::builder()
                    .max_capacity(TOKEN_CACHE_CAPACITY)
                    .time_to_live(cache_ttl)
                    .build()
            }),
        }
    }

    /// Register a named auth provider
    pub fn register(&self, name: impl Into<String>, provider: Arc<dyn AuthProviderInstance>) {
        self.providers.insert(name.into(), provider);
    }

    /// Get the default provider name
    #[must_use]
    pub const fn default_provider(&self) -> Option<&String> {
        self.default_provider.as_ref()
    }

    /// Get a provider by name
    #[must_use]
    pub fn get(&self, name: &str) -> Option<Arc<dyn AuthProviderInstance>> {
        self.providers.get(name).map(|p| Arc::clone(p.value()))
    }

    /// List all registered provider names
    #[must_use]
    pub fn list(&self) -> Vec<String> {
        self.providers.iter().map(|e| e.key().clone()).collect()
    }

    /// Authenticate using a specific provider, reusing a sign-in it already
    /// accepted for an equal [`cache_key`](AuthProviderInstance::cache_key)
    pub async fn authenticate(
        &self,
        provider_name: &str,
        req: &AuthRequest<'_>,
    ) -> anyhow::Result<AuthResult> {
        let provider = self
            .get(provider_name)
            .ok_or_else(|| anyhow::anyhow!("Auth provider '{provider_name}' not found"))?;

        let cached = self.token_cache.as_ref().and_then(|cache| {
            let key = provider.cache_key(req)?.part(provider_name).finish();
            Some((cache, key))
        });
        if let Some((cache, key)) = &cached {
            if let Some(principal) = cache.get(key) {
                return Ok(AuthResult::Authenticated(principal));
            }
        }

        let result = provider.authenticate(req).await?;
        if let (Some((cache, key)), AuthResult::Authenticated(principal)) = (cached, &result) {
            cache.insert(key, principal.clone());
        }
        Ok(result)
    }

    /// Drop expired cache entries now rather than as the cache is used
    pub fn cleanup_cache(&self) {
        if let Some(cache) = &self.token_cache {
            cache.run_pending_tasks();
        }
    }

    /// Number of cached entries
    #[must_use]
    pub fn cache_size(&self) -> usize {
        self.cleanup_cache();
        self.token_cache
            .as_ref()
            .map_or(0, |cache| cache.entry_count() as usize)
    }

    /// Number of registered providers
    #[must_use]
    pub fn provider_count(&self) -> usize {
        self.providers.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug)]
    struct MockProvider {
        name: String,
    }

    #[async_trait]
    impl AuthProviderInstance for MockProvider {
        async fn authenticate(&self, _req: &AuthRequest<'_>) -> anyhow::Result<AuthResult> {
            Ok(AuthResult::Authenticated(Principal {
                id: "test-user".to_string(),
                name: "Test User".to_string(),
                roles: vec!["user".to_string()],
                scopes: vec!["read".to_string()],
                provider: self.name.clone(),
                attributes: std::collections::HashMap::new(),
            }))
        }

        fn name(&self) -> &str {
            &self.name
        }

        fn provider_type(&self) -> &'static str {
            "mock"
        }
    }

    #[tokio::test]
    async fn test_registry_basic() {
        let registry =
            AuthProviderRegistry::new(Some("default".to_string()), Duration::from_mins(1));
        let provider = Arc::new(MockProvider {
            name: "test".to_string(),
        });
        registry.register("test", provider);

        assert_eq!(registry.provider_count(), 1);
        assert!(registry.get("test").is_some());
        assert!(registry.get("nonexistent").is_none());
    }
}
