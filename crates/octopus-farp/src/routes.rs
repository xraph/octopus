//! Per-service FARP routes in the gateway router.
//!
//! Every route FARP adds for a service carries the id `farp:<service>` and
//! origin [`RouteOrigin::Farp`]. A registration replaces all of them at once,
//! and deregistration removes them, without touching routes from the config
//! file or the admin API. Those declared routes also shadow a FARP route on the
//! same host and path, so they keep winning across re-registrations.

use crate::binding::{expand_gateway_binding, GatewayBinding};
use farp::types::RouteDescriptor;
use http::Method;
use octopus_router::{RouteBuilder, RouteCorsOverride, RouteOrigin, Router};
use std::time::Duration;
use tracing::{debug, warn};

/// `max_age` for a route CORS override whose descriptor leaves it out, the
/// same default a config route gets.
const DEFAULT_CORS_MAX_AGE_SECS: u64 = 3600;

/// The route id FARP gives every route of `service`: `farp:<service>`.
pub fn farp_route_id(service: &str) -> String {
    format!("farp:{service}")
}

/// The HTTP method a FARP route table or OpenAPI document names, if FARP
/// routes it. Anything else (`parameters`, `TRACE`, a typo) is skipped.
pub(crate) fn http_method(name: &str) -> Option<Method> {
    match name.to_uppercase().as_str() {
        "GET" => Some(Method::GET),
        "POST" => Some(Method::POST),
        "PUT" => Some(Method::PUT),
        "DELETE" => Some(Method::DELETE),
        "PATCH" => Some(Method::PATCH),
        "HEAD" => Some(Method::HEAD),
        "OPTIONS" => Some(Method::OPTIONS),
        _ => None,
    }
}

/// A FARP route builder for `service`: path `/{lowercase service}{path}`,
/// that prefix stripped before proxying, priority 100, and the upstream named
/// by the service.
pub(crate) fn service_route_builder(service: &str, path: &str, method: Method) -> RouteBuilder {
    let prefix = format!("/{}", service.to_lowercase());
    RouteBuilder::new()
        .method(method)
        .path(format!("{prefix}{path}"))
        .upstream_name(service)
        .strip_prefix(prefix)
        .priority(100)
}

/// Carry a route descriptor's per-route settings onto `builder`:
///
/// - `timeout` (a Go duration string such as `30m0s`) replaces the gateway's
///   `request_timeout` for the route.
/// - `max_body_size` (bytes, 0 or negative = unset) replaces the gateway's
///   `max_body_size` for the route.
/// - `rate_limit.requests_per_second` becomes a per-route limit of that many
///   requests per second.
/// - `cors` becomes the route's CORS override.
///
/// The other descriptor fields (`rate_limit` burst, strategy, key, status
/// code and headers, `cors.exposed_headers`, `middleware`, `cache`,
/// `metadata`, `public`, `deprecated`) have no per-route equivalent in the
/// router and are ignored.
pub(crate) fn with_route_settings(
    mut builder: RouteBuilder,
    service: &str,
    entry: &RouteDescriptor,
) -> RouteBuilder {
    if let Some(raw) = entry.timeout.as_deref().filter(|t| !t.trim().is_empty()) {
        match parse_go_duration(raw) {
            Some(timeout) if !timeout.is_zero() => builder = builder.timeout(Some(timeout)),
            Some(_) => {}
            None => warn!(
                service = %service,
                path = %entry.path,
                timeout = %raw,
                "Ignoring unparseable route timeout"
            ),
        }
    }

    if entry.max_body_size > 0 {
        let bytes = usize::try_from(entry.max_body_size).unwrap_or(usize::MAX);
        builder = builder.max_body_size(Some(bytes));
    }

    if let Some(rps) = entry
        .rate_limit
        .as_ref()
        .and_then(|rl| rl.requests_per_second)
        .and_then(|rps| u32::try_from(rps).ok())
        .filter(|rps| *rps > 0)
    {
        builder = builder.rate_limit(rps, Duration::from_secs(1));
    }

    if let Some(cors) = &entry.cors {
        builder = builder.cors(Some(RouteCorsOverride {
            allowed_origins: cors.allowed_origins.clone(),
            allowed_methods: cors.allowed_methods.clone(),
            allowed_headers: cors.allowed_headers.clone(),
            allow_credentials: cors.allow_credentials,
            max_age: cors
                .max_age
                .and_then(|secs| u64::try_from(secs).ok())
                .unwrap_or(DEFAULT_CORS_MAX_AGE_SECS),
        }));
    }

    builder
}

/// Parse a Go `time.Duration` string (`1h30m`, `30m0s`, `1.5s`, `250ms`,
/// `0`), the format forge and the Go farp module write. A bare number other
/// than 0, a negative value, or an unknown unit is `None`.
pub(crate) fn parse_go_duration(raw: &str) -> Option<Duration> {
    let s = raw.trim();
    if s == "0" {
        return Some(Duration::ZERO);
    }
    if s.is_empty() || s.starts_with('-') {
        return None;
    }
    let s = s.strip_prefix('+').unwrap_or(s);

    let mut total = 0f64;
    let mut rest = s;
    while !rest.is_empty() {
        let number_len = rest
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .unwrap_or(rest.len());
        let (number, tail) = rest.split_at(number_len);
        let value: f64 = number.parse().ok()?;
        let unit_len = tail
            .find(|c: char| c.is_ascii_digit() || c == '.')
            .unwrap_or(tail.len());
        let (unit, tail) = tail.split_at(unit_len);
        let nanos_per_unit = match unit {
            "ns" => 1.0,
            "us" | "µs" | "μs" => 1e3,
            "ms" => 1e6,
            "s" => 1e9,
            "m" => 60e9,
            "h" => 3600e9,
            _ => return None,
        };
        total = value.mul_add(nanos_per_unit, total);
        rest = tail;
    }
    if !total.is_finite() || total > u64::MAX as f64 {
        return None;
    }
    // Truncating to whole nanoseconds, as Go does.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    Some(Duration::from_nanos(total as u64))
}

/// Replace every FARP route of `service` with the routes `builders` describe.
///
/// Each builder is tagged with [`farp_route_id`] and origin
/// [`RouteOrigin::Farp`], then expanded over the `binding`'s hosts (see
/// [`expand_gateway_binding`]). All of them are built before the router
/// changes. The service's old FARP routes (that id and origin) are then
/// removed and the new ones inserted, so routes of other services, and
/// declared routes on the same paths or even with the same id, stay where they
/// are. Returns the number of routes inserted.
pub fn replace_service_routes(
    router: &Router,
    service: &str,
    builders: Vec<RouteBuilder>,
    binding: Option<&GatewayBinding>,
    route_has_auth: bool,
) -> usize {
    let id = farp_route_id(service);
    let mut routes = Vec::with_capacity(builders.len());
    for builder in builders {
        let builder = builder.id(Some(&id)).origin(RouteOrigin::Farp);
        for builder in expand_gateway_binding(builder, binding, route_has_auth) {
            match builder.build() {
                Ok(route) => routes.push(route),
                Err(e) => warn!(service = %service, error = %e, "Skipping invalid FARP route"),
            }
        }
    }

    let removed = router.remove_routes_by_id_and_origin(&id, RouteOrigin::Farp);
    let mut inserted = 0;
    for route in routes {
        let (method, path) = (route.method.clone(), route.path.clone());
        match router.add_route(route) {
            Ok(()) => inserted += 1,
            Err(e) => warn!(
                service = %service,
                method = %method,
                path = %path,
                error = %e,
                "Failed to register FARP route"
            ),
        }
    }
    debug!(service = %service, removed, inserted, "FARP routes replaced");
    inserted
}

/// Remove every FARP route of `service`. Returns the number removed.
///
/// Only routes with id [`farp_route_id`] and origin [`RouteOrigin::Farp`]
/// go. Routes of other services and declared routes on the same paths or
/// with the same id stay.
pub fn remove_service_routes(router: &Router, service: &str) -> usize {
    let removed = router.remove_routes_by_id_and_origin(&farp_route_id(service), RouteOrigin::Farp);
    debug!(service = %service, removed, "FARP routes removed");
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_go_durations() {
        for (raw, want) in [
            ("30m0s", Duration::from_secs(1800)),
            ("1h30m", Duration::from_secs(5400)),
            ("1.5s", Duration::from_millis(1500)),
            ("250ms", Duration::from_millis(250)),
            ("10us", Duration::from_micros(10)),
            ("10µs", Duration::from_micros(10)),
            ("7ns", Duration::from_nanos(7)),
            ("0", Duration::ZERO),
            ("0s", Duration::ZERO),
        ] {
            assert_eq!(parse_go_duration(raw), Some(want), "{raw}");
        }
        for raw in ["", "30", "-5s", "5d", "s", "1..5s", "abc"] {
            assert_eq!(parse_go_duration(raw), None, "{raw}");
        }
    }

    fn entry(json: serde_json::Value) -> RouteDescriptor {
        serde_json::from_value(json).unwrap()
    }

    #[test]
    fn route_settings_come_from_the_descriptor() {
        let upload = entry(serde_json::json!({
            "path": "/files",
            "methods": ["POST"],
            "protocol": "rest",
            "timeout": "30m0s",
            "max_body_size": 5_368_709_120_u64,
            "rate_limit": {"requests_per_second": 20, "burst_size": 40},
            "cors": {"allowed_origins": ["https://app.dev"], "allowed_methods": ["POST"],
                     "allowed_headers": [], "exposed_headers": [], "allow_credentials": true}
        }));
        let route = with_route_settings(
            service_route_builder("svc", "/files", Method::POST),
            "svc",
            &upload,
        )
        .build()
        .unwrap();
        assert_eq!(route.timeout, Some(Duration::from_secs(1800)));
        assert_eq!(route.max_body_size, Some(5_368_709_120));
        assert_eq!(route.rate_limit, Some((20, Duration::from_secs(1))));
        let cors = route.cors.expect("cors override");
        assert_eq!(cors.allowed_origins, ["https://app.dev"]);
        assert!(cors.allow_credentials);
        assert_eq!(cors.max_age, DEFAULT_CORS_MAX_AGE_SECS);

        // A neighbour without settings keeps the gateway defaults, and a 0
        // or unparseable value is the same as leaving it out.
        for plain in [
            serde_json::json!({"path": "/list", "methods": ["GET"], "protocol": "rest"}),
            serde_json::json!({"path": "/list", "methods": ["GET"], "protocol": "rest",
                               "timeout": "soon", "max_body_size": 0}),
        ] {
            let route = with_route_settings(
                service_route_builder("svc", "/list", Method::GET),
                "svc",
                &entry(plain),
            )
            .build()
            .unwrap();
            assert_eq!(route.timeout, None);
            assert_eq!(route.max_body_size, None);
            assert_eq!(route.rate_limit, None);
            assert!(route.cors.is_none());
        }
    }
    use crate::binding::GatewayBinding;
    use http::Method;
    use octopus_router::{HostMatch, RouteBuilder, RouteOrigin, Router};

    fn svc_route(path: &str) -> RouteBuilder {
        RouteBuilder::new()
            .method(Method::GET)
            .path(path)
            .upstream_name("svc")
            .priority(100)
    }

    fn a_dev() -> GatewayBinding {
        GatewayBinding::for_hostnames(&["a.dev".into()])
    }

    #[test]
    fn farp_route_id_prefixes_the_service() {
        assert_eq!(farp_route_id("billing"), "farp:billing");
    }

    #[test]
    fn replace_service_routes_swaps_old_routes() {
        let router = Router::new();
        let binding = a_dev();
        let added = replace_service_routes(
            &router,
            "svc",
            vec![svc_route("/svc/a")],
            Some(&binding),
            false,
        );
        assert_eq!(added, 1);
        let added = replace_service_routes(
            &router,
            "svc",
            vec![svc_route("/svc/b")],
            Some(&binding),
            false,
        );
        assert_eq!(added, 1);

        assert!(router.match_route("a.dev", &Method::GET, "/svc/a").is_err());
        let m = router.match_route("a.dev", &Method::GET, "/svc/b").unwrap();
        assert_eq!(m.route.origin, RouteOrigin::Farp);
        assert_eq!(m.route.id.as_deref(), Some("farp:svc"));
        assert_eq!(router.total_route_count(), 1);
    }

    #[test]
    fn replace_service_routes_leaves_other_services_alone() {
        let router = Router::new();
        replace_service_routes(&router, "one", vec![svc_route("/one/a")], None, false);
        replace_service_routes(&router, "two", vec![svc_route("/two/a")], None, false);
        replace_service_routes(&router, "one", vec![], None, false);

        assert!(router.match_route("", &Method::GET, "/one/a").is_err());
        assert!(router.match_route("", &Method::GET, "/two/a").is_ok());
    }

    #[test]
    fn a_declared_route_with_a_farp_id_survives_replace_and_remove() {
        let router = Router::new();
        router
            .add_route(
                RouteBuilder::new()
                    .id(Some("farp:svc"))
                    .origin(RouteOrigin::Config)
                    .method(Method::GET)
                    .path("/manual")
                    .upstream_name("lp-manual")
                    .build()
                    .unwrap(),
            )
            .unwrap();

        replace_service_routes(&router, "svc", vec![svc_route("/svc/a")], None, false);
        replace_service_routes(&router, "svc", vec![svc_route("/svc/b")], None, false);
        assert!(router.match_route("", &Method::GET, "/manual").is_ok());
        assert!(router.match_route("", &Method::GET, "/svc/a").is_err());

        assert_eq!(remove_service_routes(&router, "svc"), 1);
        let left = router.routes_by_id("farp:svc");
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].origin, RouteOrigin::Config);
    }

    #[test]
    fn http_method_knows_the_routed_methods_only() {
        assert_eq!(http_method("get"), Some(Method::GET));
        assert_eq!(http_method("OPTIONS"), Some(Method::OPTIONS));
        assert_eq!(http_method("parameters"), None);
        assert_eq!(http_method("TRACE"), None);
    }

    #[test]
    fn remove_service_routes_keeps_manual_routes() {
        let router = Router::new();
        let binding = a_dev();
        replace_service_routes(
            &router,
            "svc",
            vec![svc_route("/svc/a")],
            Some(&binding),
            false,
        );
        router
            .add_route(
                RouteBuilder::new()
                    .id(Some("lpr-1"))
                    .origin(RouteOrigin::Admin)
                    .method(Method::GET)
                    .path("/svc/a")
                    .host(HostMatch::Exact("a.dev".into()))
                    .upstream_name("lp-manual")
                    .build()
                    .unwrap(),
            )
            .unwrap();

        assert_eq!(remove_service_routes(&router, "svc"), 1);

        let m = router.match_route("a.dev", &Method::GET, "/svc/a").unwrap();
        assert_eq!(m.route.upstream_name, "lp-manual");
        assert_eq!(router.routes_by_id("lpr-1").len(), 1);
        assert_eq!(router.total_route_count(), 1);
    }
}
