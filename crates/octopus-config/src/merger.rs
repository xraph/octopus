//! Configuration file merging
//!
//! Supports loading and merging multiple configuration files.
//! Later files override earlier files, allowing for layered configuration:
//! - base.yaml (defaults)
//! - environment.yaml (env-specific)
//! - secrets.yaml (sensitive values)
//! - local.yaml (developer overrides)

use crate::types::{Config, GatewayConfig, PluginConfig, RouteConfig, UpstreamConfig};
use octopus_core::Result;
use octopus_router::HostMatch;
use std::collections::HashMap;

/// Merge multiple configurations together
///
/// Later configs override earlier configs. Arrays are concatenated.
///
/// # Example
///
/// ```no_run
/// use octopus_config::{load_str, merge_configs, ConfigFormat};
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let yaml = "gateway:\n  listen: \"127.0.0.1:8080\"\n";
/// let base = load_str(yaml, ConfigFormat::Yaml)?;
/// let override_config = load_str(yaml, ConfigFormat::Yaml)?;
///
/// let merged = merge_configs(vec![base, override_config])?;
/// # Ok(())
/// # }
/// ```
pub fn merge_configs(configs: Vec<Config>) -> Result<Config> {
    if configs.is_empty() {
        return Err(octopus_core::Error::Config(
            "No configurations to merge".to_string(),
        ));
    }

    let mut result = configs[0].clone();

    for config in configs.iter().skip(1) {
        result = merge_two_configs(result, config.clone())?;
    }

    Ok(result)
}

/// Merge two configurations
fn merge_two_configs(mut base: Config, overlay: Config) -> Result<Config> {
    // Merge gateway config
    base.gateway = merge_gateway_config(base.gateway, overlay.gateway);

    // Merge upstreams (by name, or append if new)
    base.upstreams = merge_upstreams(base.upstreams, overlay.upstreams);

    // Merge routes (by path, or append if new)
    base.routes = merge_routes(base.routes, overlay.routes);

    // Merge plugins (by name, or append if new)
    base.plugins = merge_plugins(base.plugins, overlay.plugins);

    // Merge observability
    base.observability = overlay.observability;

    Ok(base)
}

/// Merge gateway configurations
fn merge_gateway_config(base: GatewayConfig, overlay: GatewayConfig) -> GatewayConfig {
    // Only override non-default values from overlay
    // This is a simple strategy - overlay wins
    GatewayConfig {
        listen: overlay.listen,
        workers: if overlay.workers > 0 {
            overlay.workers
        } else {
            base.workers
        },
        request_timeout: overlay.request_timeout,
        shutdown_timeout: overlay.shutdown_timeout,
        pre_stop_delay: overlay.pre_stop_delay,
        max_body_size: overlay.max_body_size,
        stream_request_bodies: overlay.stream_request_bodies,
        stream_response_bodies: overlay.stream_response_bodies,
        request_buffer_size: overlay.request_buffer_size,
        max_connections_per_upstream: overlay.max_connections_per_upstream,
        request_limits: overlay.request_limits,
        tls: overlay.tls.or(base.tls),
        compression: overlay.compression,
        internal_route_prefix: overlay.internal_route_prefix.or(base.internal_route_prefix),
        probes: overlay.probes,
        enforce_sni_check: overlay.enforce_sni_check,
        security_headers: overlay.security_headers,
        http3: overlay.http3,
    }
}

/// Merge upstreams by name
fn merge_upstreams(
    mut base: Vec<UpstreamConfig>,
    overlay: Vec<UpstreamConfig>,
) -> Vec<UpstreamConfig> {
    let mut upstream_map: HashMap<String, UpstreamConfig> =
        base.drain(..).map(|u| (u.name.clone(), u)).collect();

    // Override or add upstreams from overlay
    for upstream in overlay {
        upstream_map.insert(upstream.name.clone(), upstream);
    }

    upstream_map.into_values().collect()
}

/// The identity two layers' routes are matched by when merging: the `id`
/// when set, otherwise the path plus the sorted, deduplicated hosts. Hosts are
/// normalized the way the router sees them (so `API.Acme.Dev.` and
/// `api.acme.dev` are one host); a host that does not parse falls back to its
/// trimmed, lowercased text and is left for validation to report. The same
/// path on different hosts is two routes, not an override.
fn route_merge_key(route: &RouteConfig) -> String {
    if let Some(id) = &route.id {
        return id.clone();
    }
    let mut hosts: Vec<String> = route
        .hosts
        .iter()
        .map(|h| {
            HostMatch::parse_pattern(h)
                .ok()
                .and_then(|m| m.pattern())
                .unwrap_or_else(|| h.trim().to_ascii_lowercase())
        })
        .collect();
    hosts.sort();
    hosts.dedup();
    format!("{}|{}", route.path, hosts.join(","))
}

/// Merge routes by [`route_merge_key`]
fn merge_routes(mut base: Vec<RouteConfig>, overlay: Vec<RouteConfig>) -> Vec<RouteConfig> {
    let mut route_map: HashMap<String, RouteConfig> =
        base.drain(..).map(|r| (route_merge_key(&r), r)).collect();

    // Override or add routes from overlay
    for route in overlay {
        route_map.insert(route_merge_key(&route), route);
    }

    route_map.into_values().collect()
}

/// Merge plugins by name
fn merge_plugins(mut base: Vec<PluginConfig>, overlay: Vec<PluginConfig>) -> Vec<PluginConfig> {
    let mut plugin_map: HashMap<String, PluginConfig> =
        base.drain(..).map(|p| (p.name.clone(), p)).collect();

    // Override or add plugins from overlay
    for plugin in overlay {
        plugin_map.insert(plugin.name.clone(), plugin);
    }

    plugin_map.into_values().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{CompressionConfig, ObservabilityConfig};
    use std::net::SocketAddr;
    use std::time::Duration;

    fn create_test_config(listen_port: u16, workers: usize) -> Config {
        Config {
            gateway: GatewayConfig {
                listen: format!("127.0.0.1:{listen_port}")
                    .parse::<SocketAddr>()
                    .unwrap(),
                workers,
                request_timeout: Duration::from_secs(30),
                shutdown_timeout: Duration::from_secs(10),
                pre_stop_delay: Duration::from_secs(5),
                max_body_size: 10 * 1024 * 1024,
                stream_request_bodies: true,
                stream_response_bodies: true,
                request_buffer_size: 1024 * 1024,
                max_connections_per_upstream: 128,
                request_limits: crate::types::RequestLimitsConfig::default(),
                tls: None,
                compression: CompressionConfig::default(),
                internal_route_prefix: None,
                probes: crate::types::ProbeConfig::default(),
                enforce_sni_check: true,
                security_headers: Default::default(),
                http3: Default::default(),
            },
            upstreams: vec![],
            routes: vec![],
            plugins: vec![],
            farp: Default::default(),
            observability: ObservabilityConfig::default(),
            auth_providers: Default::default(),
            auth: Default::default(),
            cors: None,
            admin: Default::default(),
            grpc: Default::default(),
            graphql: Default::default(),
            kubernetes: Default::default(),
        }
    }

    #[test]
    fn test_merge_two_configs() {
        let base = create_test_config(8080, 4);
        let overlay = create_test_config(9090, 8);

        let merged = merge_two_configs(base, overlay).unwrap();

        // Overlay should win
        assert_eq!(merged.gateway.listen.port(), 9090);
        assert_eq!(merged.gateway.workers, 8);
    }

    #[test]
    fn test_merge_upstreams() {
        let upstream1 = UpstreamConfig {
            name: "service1".to_string(),
            instances: vec![],
            lb_policy: "round_robin".to_string(),
            health_check: None,
            circuit_breaker: None,
        };

        let upstream2 = UpstreamConfig {
            name: "service2".to_string(),
            instances: vec![],
            lb_policy: "round_robin".to_string(),
            health_check: None,
            circuit_breaker: None,
        };

        let upstream1_override = UpstreamConfig {
            name: "service1".to_string(),
            instances: vec![], // Different config
            lb_policy: "least_conn".to_string(),
            health_check: None,
            circuit_breaker: None,
        };

        let base = vec![upstream1];
        let overlay = vec![upstream1_override, upstream2];

        let merged = merge_upstreams(base, overlay);

        assert_eq!(merged.len(), 2);

        // Find service1 and verify it was overridden
        let service1 = merged.iter().find(|u| u.name == "service1").unwrap();
        assert_eq!(service1.lb_policy, "least_conn");
    }

    #[test]
    fn test_merge_multiple_configs() {
        let config1 = create_test_config(8080, 4);
        let config2 = create_test_config(9090, 8);
        let config3 = create_test_config(9091, 16);

        let merged = merge_configs(vec![config1, config2, config3]).unwrap();

        // Last config should win
        assert_eq!(merged.gateway.listen.port(), 9091);
        assert_eq!(merged.gateway.workers, 16);
    }

    #[test]
    fn test_merge_empty_configs() {
        let result = merge_configs(vec![]);
        assert!(result.is_err());
    }

    fn route(yaml: &str) -> RouteConfig {
        serde_yaml::from_str(yaml).unwrap()
    }

    #[test]
    fn merge_keeps_same_path_on_different_hosts() {
        let base = vec![route("{path: /x, upstream: a, hosts: [a.dev]}")];
        let overlay = vec![route("{path: /x, upstream: b, hosts: [b.dev]}")];

        let merged = merge_routes(base, overlay);

        assert_eq!(merged.len(), 2);
    }

    #[test]
    fn merge_overrides_same_path_and_hosts_in_any_order_or_case() {
        let base = vec![route("{path: /x, upstream: a, hosts: [a.dev, B.dev]}")];
        let overlay = vec![route("{path: /x, upstream: b, hosts: [b.dev, a.dev]}")];

        let merged = merge_routes(base, overlay);

        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].upstream, "b");
    }

    #[test]
    fn merge_overrides_hosts_that_differ_only_by_trailing_dot_case_or_repeats() {
        let base = vec![route("{path: /x, upstream: a, hosts: [api.acme.dev]}")];
        let overlay = vec![route(
            "{path: /x, upstream: b, hosts: ['API.Acme.Dev.', ' api.acme.dev ']}",
        )];

        let merged = merge_routes(base, overlay);

        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].upstream, "b");
    }

    #[test]
    fn merge_matches_routes_by_id_when_set() {
        let base = vec![route("{id: web, path: /old, upstream: a}")];
        let overlay = vec![route("{id: web, path: /new, upstream: b}")];

        let merged = merge_routes(base, overlay);

        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].path, "/new");
    }

    #[test]
    fn route_merge_key_uses_id_then_path_and_sorted_hosts() {
        assert_eq!(
            route_merge_key(&route("{id: web, path: /x, upstream: a}")),
            "web"
        );
        assert_eq!(
            route_merge_key(&route("{path: /x, upstream: a, hosts: [B.dev, a.dev]}")),
            "/x|a.dev,b.dev"
        );
        assert_eq!(
            route_merge_key(&route(
                "{path: /x, upstream: a, hosts: ['*.A.dev.', a.dev, a.dev]}"
            )),
            "/x|*.a.dev,a.dev"
        );
        // An unparseable host still yields a key; validation reports it later.
        assert_eq!(
            route_merge_key(&route("{path: /x, upstream: a, hosts: [' API.*.Dev ']}")),
            "/x|api.*.dev"
        );
        assert_eq!(route_merge_key(&route("{path: /x, upstream: a}")), "/x|");
    }
}
