//! Schema registry using external farp implementation with Octopus-specific features

use crate::adapter::ExternalSchemaRegistry;
use crate::manifest::SchemaManifest;
use crate::schema::SchemaDescriptor;
use dashmap::DashMap;
use governor::{Quota, RateLimiter};
use octopus_core::{Error, Result};
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::SystemTime;
use tracing::{debug, info, warn};

/// Service registration using external farp types
#[derive(Debug, Clone)]
pub struct ServiceRegistration {
    /// Service name
    pub service_name: String,
    /// Registration time
    pub registered_at: SystemTime,
    /// Last updated time
    pub updated_at: SystemTime,
    /// Schema manifest
    pub manifest: SchemaManifest,
    /// Fetched schemas
    pub schemas: Vec<SchemaDescriptor>,
    /// Manifest fetch URL (for heartbeat retry, §17.4.1)
    pub manifest_url: Option<String>,
    /// The last registration could not fetch any of its schemas, so the
    /// gateway kept the service's previous FARP routes. Each heartbeat retries
    /// the fetch until it works.
    pub schema_retry_pending: bool,
}

impl ServiceRegistration {
    /// Create a new service registration
    #[must_use]
    pub fn new(manifest: SchemaManifest) -> Self {
        let now = SystemTime::now();
        Self {
            service_name: manifest.service_name.clone(),
            registered_at: now,
            updated_at: now,
            manifest,
            schemas: Vec::new(),
            manifest_url: None,
            schema_retry_pending: false,
        }
    }

    /// Update the registration with new manifest
    pub fn update(&mut self, manifest: SchemaManifest) {
        self.manifest = manifest;
        self.updated_at = SystemTime::now();
    }

    /// Add a schema to the registration
    pub fn add_schema(&mut self, schema: SchemaDescriptor) {
        self.schemas.push(schema);
        self.updated_at = SystemTime::now();
    }
}

type ServiceRateLimiter = RateLimiter<
    governor::state::direct::NotKeyed,
    governor::state::InMemoryState,
    governor::clock::DefaultClock,
>;

/// Schema registry wrapping external farp registry with Octopus features
#[derive(Clone)]
pub struct SchemaRegistry {
    /// External farp registry (async)
    external_registry: Arc<dyn ExternalSchemaRegistry>,
    /// Local cache for sync API compatibility
    services: Arc<DashMap<String, ServiceRegistration>>,
    /// Rate limiter per service (updates per minute)
    rate_limiters: Arc<DashMap<String, Arc<ServiceRateLimiter>>>,
    /// Maximum updates per minute per service
    max_updates_per_minute: u32,
    /// Schema cache TTL - if set, schemas older than this are considered stale
    schema_cache_ttl: Option<std::time::Duration>,
}

impl std::fmt::Debug for SchemaRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SchemaRegistry")
            .field("max_updates_per_minute", &self.max_updates_per_minute)
            .field("service_count", &self.services.len())
            .finish()
    }
}

impl Default for SchemaRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl SchemaRegistry {
    /// Create a new schema registry with default rate limit (60 updates/minute)
    #[must_use]
    pub fn new() -> Self {
        Self::with_rate_limit(60)
    }

    /// Create a new schema registry with custom rate limit
    #[must_use]
    pub fn with_rate_limit(max_updates_per_minute: u32) -> Self {
        // Create external farp memory registry
        let external_registry: Arc<dyn ExternalSchemaRegistry> =
            Arc::new(farp::registry::memory::MemoryRegistry::new());

        Self {
            external_registry,
            services: Arc::new(DashMap::new()),
            rate_limiters: Arc::new(DashMap::new()),
            max_updates_per_minute,
            schema_cache_ttl: None,
        }
    }

    /// Create a new schema registry with a schema cache TTL
    ///
    /// Schemas older than the TTL will be cleared when retrieved via `get_service()`.
    #[must_use]
    pub fn with_cache_ttl(ttl: std::time::Duration) -> Self {
        let mut registry = Self::new();
        registry.schema_cache_ttl = Some(ttl);
        registry
    }

    /// Create a registry with custom external registry implementation
    #[must_use]
    pub fn with_external_registry(
        external_registry: Arc<dyn ExternalSchemaRegistry>,
        max_updates_per_minute: u32,
    ) -> Self {
        Self {
            external_registry,
            services: Arc::new(DashMap::new()),
            rate_limiters: Arc::new(DashMap::new()),
            max_updates_per_minute,
            schema_cache_ttl: None,
        }
    }

    /// Check rate limit for a service
    fn check_rate_limit(&self, service_name: &str) -> Result<()> {
        // Get or create rate limiter for this service
        let limiter = self
            .rate_limiters
            .entry(service_name.to_string())
            .or_insert_with(|| {
                let quota =
                    Quota::per_minute(NonZeroU32::new(self.max_updates_per_minute).unwrap());
                Arc::new(RateLimiter::direct(quota))
            });

        // Check if we can proceed
        if limiter.check() == Ok(()) {
            Ok(())
        } else {
            warn!(
                service = %service_name,
                max_per_minute = self.max_updates_per_minute,
                "Rate limit exceeded for service schema updates"
            );
            Err(Error::Farp(format!(
                "Rate limit exceeded for service '{}': max {} updates per minute",
                service_name, self.max_updates_per_minute
            )))
        }
    }

    /// Convert local manifest to external format.
    ///
    /// The farp crate's registry only takes manifests whose minor version is
    /// at most its own protocol version (1.1.0), while services on newer farp
    /// releases send 1.3.x. Octopus has already checked the major version, so
    /// the copy handed to the farp registry carries the crate's version.
    fn to_external_manifest(
        &self,
        manifest: &SchemaManifest,
    ) -> Result<farp::types::SchemaManifest> {
        // Both types share the wire format, so serde converts between them.
        let json = serde_json::to_value(manifest)
            .map_err(|e| Error::Farp(format!("Failed to serialize manifest: {e}")))?;
        let mut external: farp::types::SchemaManifest = serde_json::from_value(json)
            .map_err(|e| Error::Farp(format!("Failed to convert manifest: {e}")))?;
        if !farp::is_compatible(&external.version)
            && crate::manifest::is_compatible(&external.version)
        {
            farp::PROTOCOL_VERSION.clone_into(&mut external.version);
        }
        Ok(external)
    }

    /// Register a service
    pub async fn register_service(&self, manifest: SchemaManifest) -> Result<()> {
        let service_name = manifest.service_name.clone();

        // Check rate limit for updates
        self.check_rate_limit(&service_name)?;

        // Convert to external manifest format
        let external_manifest = self.to_external_manifest(&manifest)?;

        // Use external registry
        self.external_registry
            .register_manifest(&external_manifest)
            .await
            .map_err(|e| {
                Error::Farp(format!(
                    "Failed to register service in external registry: {e}"
                ))
            })?;

        // Update local cache
        let instance_id = manifest.instance_id.clone();
        let registration = ServiceRegistration::new(manifest);
        let replaced = self.services.insert(service_name.clone(), registration);

        // The external registry is keyed by instance id, and a restarted
        // service comes back under a new one. Without this, every restart
        // left the previous instance's whole manifest behind for good.
        if let Some(old) = replaced.filter(|old| old.manifest.instance_id != instance_id) {
            self.forget_external_instance(&old.manifest.instance_id)
                .await;
        }

        info!(service = %service_name, "Service registered");
        Ok(())
    }

    /// Remove `instance_id` from the external registry. A miss is fine: the
    /// instance may never have reached it.
    async fn forget_external_instance(&self, instance_id: &str) {
        if let Err(e) = self.external_registry.delete_manifest(instance_id).await {
            debug!(instance_id = %instance_id, error = %e, "Instance not removed from external registry");
        }
    }

    /// Update a service registration
    pub async fn update_service(&self, manifest: SchemaManifest) -> Result<()> {
        let service_name = manifest.service_name.clone();

        // Check rate limit for updates
        self.check_rate_limit(&service_name)?;

        // Convert to external manifest format
        let external_manifest = self.to_external_manifest(&manifest)?;

        // Update in external registry
        self.external_registry
            .update_manifest(&external_manifest)
            .await
            .map_err(|e| {
                Error::Farp(format!(
                    "Failed to update service in external registry: {e}"
                ))
            })?;

        // Update local cache
        if let Some(mut reg) = self.services.get_mut(&service_name) {
            reg.update(manifest);
            info!(service = %service_name, "Service updated");
            Ok(())
        } else {
            Err(Error::Farp(format!(
                "Service '{service_name}' not registered"
            )))
        }
    }

    /// Deregister a service
    pub async fn deregister_service(&self, service_name: &str) -> Result<()> {
        let (_, registration) = self
            .services
            .remove(service_name)
            .ok_or_else(|| Error::Farp(format!("Service '{service_name}' not registered")))?;
        self.forget_external_instance(&registration.manifest.instance_id)
            .await;

        info!(service = %service_name, "Service deregistered");
        Ok(())
    }

    /// Get a service registration
    ///
    /// Returns the registration as-is. Schemas may be stale if `schema_cache_ttl` is set
    /// and the registration hasn't been refreshed. Use `needs_schema_refresh()` to check
    /// staleness without clearing schemas.
    pub fn get_service(&self, service_name: &str) -> Result<ServiceRegistration> {
        let registration = self
            .services
            .get(service_name)
            .map(|reg| reg.clone())
            .ok_or_else(|| Error::Farp(format!("Service '{service_name}' not registered")))?;

        Ok(registration)
    }

    /// Check if a service's schemas need refreshing (expired past TTL)
    ///
    /// Unlike `get_service()`, this does not clear or modify schemas — it only checks
    /// whether the TTL has been exceeded so the caller can trigger a re-fetch.
    pub fn needs_schema_refresh(&self, service_name: &str) -> bool {
        if let Some(ttl) = self.schema_cache_ttl {
            if let Some(reg) = self.services.get(service_name) {
                if let Ok(elapsed) = reg.updated_at.elapsed() {
                    if elapsed > ttl {
                        debug!(
                            service = %service_name,
                            elapsed_secs = elapsed.as_secs(),
                            ttl_secs = ttl.as_secs(),
                            "Schema cache expired, refresh needed"
                        );
                        return true;
                    }
                }
            }
        }
        false
    }

    /// List all registered services
    #[must_use]
    pub fn list_services(&self) -> Vec<String> {
        self.services
            .iter()
            .map(|entry| entry.key().clone())
            .collect()
    }

    /// Add a schema to a service
    pub fn add_schema(&self, service_name: &str, schema: SchemaDescriptor) -> Result<()> {
        if let Some(mut reg) = self.services.get_mut(service_name) {
            reg.add_schema(schema);
            Ok(())
        } else {
            Err(Error::Farp(format!(
                "Service '{service_name}' not registered"
            )))
        }
    }

    /// Get schemas for a service
    pub fn get_schemas(&self, service_name: &str) -> Result<Vec<SchemaDescriptor>> {
        // Clone the schemas alone, not the whole registration and its manifest.
        self.services
            .get(service_name)
            .map(|reg| reg.schemas.clone())
            .ok_or_else(|| Error::Farp(format!("Service '{service_name}' not registered")))
    }

    /// Get total number of registered services
    #[must_use]
    pub fn service_count(&self) -> usize {
        self.services.len()
    }

    /// Update heartbeat for an instance (update last-seen time)
    pub fn heartbeat(&self, instance_id: &str) -> Result<()> {
        // Find the service by instance_id
        for mut entry in self.services.iter_mut() {
            if entry.manifest.instance_id == instance_id {
                entry.updated_at = SystemTime::now();
                return Ok(());
            }
        }
        Err(Error::Farp(format!("Instance '{instance_id}' not found")))
    }

    /// Deregister a service by instance ID. Returns the name of the service
    /// that instance belonged to.
    pub fn deregister_by_instance_id(&self, instance_id: &str) -> Result<String> {
        // Find and remove the service by instance_id
        let service_name = {
            let mut found = None;
            for entry in self.services.iter() {
                if entry.manifest.instance_id == instance_id {
                    found = Some(entry.key().clone());
                    break;
                }
            }
            found
        };

        if let Some(name) = service_name {
            // Remove from external registry (best-effort)
            let ext_id = instance_id.to_string();
            let external = self.external_registry.clone();
            tokio::spawn(async move {
                if let Err(e) = external.delete_manifest(&ext_id).await {
                    debug!(instance_id = %ext_id, error = %e, "Instance not removed from external registry");
                }
            });

            self.services.remove(&name);
            info!(instance_id = %instance_id, service = %name, "Service instance deregistered");
            Ok(name)
        } else {
            Err(Error::Farp(format!("Instance '{instance_id}' not found")))
        }
    }

    /// Get mutable reference to services map (for storing `manifest_url`, etc.)
    #[must_use]
    pub fn services_mut(&self) -> &DashMap<String, ServiceRegistration> {
        &self.services
    }

    /// Get reference to underlying external registry
    #[must_use]
    pub fn external_registry(&self) -> &Arc<dyn ExternalSchemaRegistry> {
        &self.external_registry
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_test_manifest(name: &str, version: &str) -> SchemaManifest {
        let mut manifest = SchemaManifest::new(name, version, format!("{name}-{version}"));
        // Add required health endpoint for external registry validation
        manifest.endpoints.health = "http://localhost:8080/health".to_string();
        manifest
    }

    #[test]
    fn test_service_registration() {
        let manifest = create_test_manifest("test-service", "1.0.0");
        let registration = ServiceRegistration::new(manifest.clone());

        assert_eq!(registration.service_name, "test-service");
        assert_eq!(registration.manifest.service_name, manifest.service_name);
    }

    /// forge on farp 1.3.1 sends protocol version "1.3.1"; the farp crate's
    /// own registry (protocol 1.1.0) refused it with "incompatible protocol
    /// version" before the version was normalised.
    #[tokio::test]
    async fn registers_and_updates_a_newer_minor_manifest() {
        let registry = SchemaRegistry::new();
        let mut manifest = create_test_manifest("billing", "1.4.0");
        manifest.version = "1.3.1".to_string();

        registry.register_service(manifest.clone()).await.unwrap();
        registry.update_service(manifest).await.unwrap();
        let stored = registry.get_service("billing").unwrap();
        assert_eq!(stored.manifest.version, "1.3.1");
    }

    #[tokio::test]
    async fn rejects_another_major_in_the_farp_registry() {
        let registry = SchemaRegistry::new();
        let mut manifest = create_test_manifest("billing", "1.4.0");
        manifest.version = "2.0.0".to_string();
        assert!(registry.register_service(manifest).await.is_err());
    }

    #[tokio::test]
    async fn test_registry_register() {
        let registry = SchemaRegistry::new();
        let manifest = create_test_manifest("test-service", "1.0.0");

        registry.register_service(manifest).await.unwrap();
        assert_eq!(registry.service_count(), 1);

        let service = registry.get_service("test-service").unwrap();
        assert_eq!(service.service_name, "test-service");
    }

    #[tokio::test]
    async fn test_registry_update() {
        let registry = SchemaRegistry::new();
        let manifest = create_test_manifest("test-service", "1.0.0");

        registry.register_service(manifest.clone()).await.unwrap();

        // Update with same instance_id but different version
        let mut updated_manifest = manifest.clone();
        updated_manifest.service_version = "2.0.0".to_string();
        registry.update_service(updated_manifest).await.unwrap();

        let service = registry.get_service("test-service").unwrap();
        assert_eq!(service.manifest.service_version, "2.0.0");
    }

    #[tokio::test]
    async fn test_registry_deregister() {
        let registry = SchemaRegistry::new();
        let manifest = create_test_manifest("test-service", "1.0.0");

        registry.register_service(manifest).await.unwrap();
        assert_eq!(registry.service_count(), 1);

        registry.deregister_service("test-service").await.unwrap();
        assert_eq!(registry.service_count(), 0);

        assert!(registry.get_service("test-service").is_err());
    }

    #[tokio::test]
    async fn test_registry_list_services() {
        let registry = SchemaRegistry::new();

        for i in 1..=3 {
            let manifest = create_test_manifest(&format!("service-{i}"), "1.0.0");
            registry.register_service(manifest).await.unwrap();
        }

        let services = registry.list_services();
        assert_eq!(services.len(), 3);
        assert!(services.contains(&"service-1".to_string()));
        assert!(services.contains(&"service-2".to_string()));
        assert!(services.contains(&"service-3".to_string()));
    }

    #[tokio::test]
    async fn test_external_registry_integration() {
        let registry = SchemaRegistry::new();
        let manifest = create_test_manifest("test-service", "1.0.0");

        // Register via wrapped registry
        registry.register_service(manifest.clone()).await.unwrap();

        // Verify it's in the external registry
        let external_registry = registry.external_registry();
        let instance_id = format!("{}-{}", manifest.service_name, manifest.service_version);

        let external_manifest = external_registry.get_manifest(&instance_id).await.unwrap();

        assert_eq!(external_manifest.service_name, "test-service");
    }

    /// How many manifests the external registry holds across all services.
    async fn external_manifest_count(registry: &SchemaRegistry) -> usize {
        registry
            .external_registry()
            .list_manifests("")
            .await
            .unwrap()
            .len()
    }

    #[tokio::test]
    async fn re_registering_under_a_new_instance_id_replaces_the_external_manifest() {
        let registry = SchemaRegistry::new();
        for restart in 0..5 {
            let mut manifest = create_test_manifest("svc", "1.0.0");
            manifest.instance_id = format!("svc-{restart}");
            manifest.update_checksum().unwrap();
            registry.register_service(manifest).await.unwrap();
        }

        assert_eq!(external_manifest_count(&registry).await, 1);
        let latest = registry
            .external_registry()
            .get_manifest("svc-4")
            .await
            .unwrap();
        assert_eq!(latest.instance_id, "svc-4");
    }

    #[tokio::test]
    async fn deregistering_removes_the_external_manifest() {
        let registry = SchemaRegistry::new();
        let mut manifest = create_test_manifest("by-name", "1.0.0");
        manifest.instance_id = "by-name-a".to_string();
        manifest.update_checksum().unwrap();
        registry.register_service(manifest).await.unwrap();
        let mut manifest = create_test_manifest("by-id", "1.0.0");
        manifest.instance_id = "by-id-a".to_string();
        manifest.update_checksum().unwrap();
        registry.register_service(manifest).await.unwrap();
        assert_eq!(external_manifest_count(&registry).await, 2);

        registry.deregister_service("by-name").await.unwrap();
        assert_eq!(external_manifest_count(&registry).await, 1);

        registry.deregister_by_instance_id("by-id-a").unwrap();
        // That removal runs on a spawned task.
        for _ in 0..100 {
            if external_manifest_count(&registry).await == 0 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(external_manifest_count(&registry).await, 0);
    }
}
