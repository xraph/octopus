//! Configuration builder

use crate::types::{Config, GatewayConfig, ObservabilityConfig};
use std::net::SocketAddr;

/// Builder for constructing configuration programmatically
#[derive(Debug, Default)]
pub struct ConfigBuilder {
    gateway: Option<GatewayConfig>,
}

impl ConfigBuilder {
    /// Create a new configuration builder
    pub fn new() -> Self {
        Self::default()
    }

    /// Set gateway configuration
    pub fn gateway(mut self, gateway: GatewayConfig) -> Self {
        self.gateway = Some(gateway);
        self
    }

    /// Set listen address
    pub fn listen(mut self, addr: SocketAddr) -> Self {
        let gateway = self.gateway.get_or_insert_with(|| GatewayConfig {
            listen: addr,
            workers: 0,
            request_timeout: std::time::Duration::from_secs(30),
            shutdown_timeout: std::time::Duration::from_secs(30),
            pre_stop_delay: std::time::Duration::from_secs(5),
            max_body_size: 10 * 1024 * 1024,
            stream_request_bodies: true,
            stream_response_bodies: true,
            request_buffer_size: 1024 * 1024,
            max_connections_per_upstream: 128,
            request_limits: crate::types::RequestLimitsConfig::default(),
            tls: None,
            compression: crate::types::CompressionConfig::default(),
            internal_route_prefix: Some("__".to_string()),
            probes: crate::types::ProbeConfig::default(),
            enforce_sni_check: true,
            security_headers: Default::default(),
            http3: Default::default(),
        });
        gateway.listen = addr;
        self
    }

    /// Build the configuration
    pub fn build(self) -> octopus_core::Result<Config> {
        let gateway = self
            .gateway
            .ok_or_else(|| octopus_core::Error::Config("gateway is required".to_string()))?;

        Ok(Config {
            gateway,
            upstreams: Vec::new(),
            routes: Vec::new(),
            plugins: Vec::new(),
            farp: crate::types::FarpConfig::default(),
            observability: ObservabilityConfig::default(),
            auth_providers: std::collections::HashMap::new(),
            auth: crate::types::AuthConfig::default(),
            cors: None,
            admin: crate::types::AdminConfig::default(),
            grpc: crate::types::GrpcConfig::default(),
            graphql: crate::types::GraphQLConfig::default(),
            kubernetes: crate::types::KubernetesConfig::default(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_config_builder() {
        let addr: SocketAddr = "127.0.0.1:8080".parse().unwrap();

        let config = ConfigBuilder::new().listen(addr).build().unwrap();

        assert_eq!(config.gateway.listen, addr);
    }

    #[test]
    fn test_builder_missing_gateway() {
        let result = ConfigBuilder::new().build();
        assert!(result.is_err());
    }
}
