//! A route's role, scope and rule requirements hold for callers without
//! credentials, and the identity headers an upstream receives come from the
//! gateway, never from the client.
//!
//! Each test runs a real gateway (from YAML) without `auth.global_enforce`, in
//! front of an upstream that records the headers it receives.

mod support;

use bytes::Bytes;
use http::Method;
use http_body_util::Full;
use support::{spawn_upstream, Gateway, Upstream};

/// `reader` has a scope, `plain` has none. Both have the role every API key
/// gets, `api_consumer`.
const ROUTES: &str = r#"  - {path: /open, methods: [GET, OPTIONS], upstream: up}
  - {path: /named, methods: [GET], upstream: up, auth_provider: keys}
  - {path: /role, methods: [GET, OPTIONS], upstream: up, require_roles: [api_consumer]}
  - {path: /scope, methods: [GET], upstream: up, require_scopes: [read]}
  - {path: /rule, methods: [GET], upstream: up, authz_rule: 'request.method == "GET"'}
  - {path: /rule/scope, methods: [GET, POST], upstream: up, authz_rule: 'has_scope("read") && request.method == "GET"'}
  - {path: /rule/role, methods: [GET], upstream: up, authz_rule: 'has_role("admin")'}
  - {path: /rule/broken, methods: [GET], upstream: up, authz_rule: 'has_role('}
  - {path: /staff, methods: [GET], upstream: up, require_roles: [admin]}
  - {path: /public, methods: [GET], upstream: up, skip_auth: true, require_roles: [admin]}
  - {path: /skipped/page, methods: [GET], upstream: up, require_roles: [admin]}
auth_providers:
  keys:
    type: api_key
    header_name: X-API-Key
    keys:
      - {key: reader-key, name: reader, scopes: [read]}
      - {key: plain-key, name: plain}
"#;

const AUTH: &str = r#"auth:
  default_provider: keys
  global_enforce: false
  skip_paths: ["/skipped/*"]
"#;

const IDENTITY: [&str; 3] = ["x-auth-principal", "x-auth-roles", "x-auth-scopes"];

async fn start(auth: &str) -> (Upstream, Gateway) {
    let upstream = spawn_upstream().await;
    let gw = Gateway::start(upstream.addr(), "", &format!("{ROUTES}{auth}")).await;
    (upstream, gw)
}

/// Send a request with an API key (if any) and extra headers.
async fn send(
    gw: &Gateway,
    method: Method,
    path: &str,
    key: Option<&str>,
    headers: &[(&str, &str)],
) -> (u16, String) {
    let mut req = http::Request::builder()
        .method(method)
        .uri(format!("http://{}{path}", gw.addr));
    if let Some(key) = key {
        req = req.header("x-api-key", key);
    }
    for (name, value) in headers {
        req = req.header(*name, *value);
    }
    support::send(req.body(Full::new(Bytes::new())).unwrap()).await
}

/// The identity headers of the last request the upstream received.
fn identity(upstream: &Upstream) -> [Option<String>; 3] {
    let headers = upstream.last_headers().expect("a request upstream");
    IDENTITY.map(|name| {
        let values: Vec<_> = headers
            .get_all(name)
            .iter()
            .map(|v| v.to_str().unwrap())
            .collect();
        (!values.is_empty()).then(|| values.join("|"))
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_route_with_requirements_refuses_a_caller_without_credentials() {
    let (upstream, gw) = start(AUTH).await;
    let mut statuses = Vec::new();
    for path in ["/role", "/scope", "/rule", "/staff"] {
        statuses.push((path, send(&gw, Method::GET, path, None, &[]).await.0));
    }
    assert_eq!(
        statuses,
        [
            ("/role", 401),
            ("/scope", 401),
            ("/rule", 401),
            ("/staff", 401)
        ]
    );
    assert_eq!(
        upstream.hits(),
        0,
        "no refused request reaches the upstream"
    );
    gw.stop().await;
}

/// With no provider to check a token, nobody can meet the requirement. That is
/// the same configuration error as `global_enforce` without a provider.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_route_with_requirements_and_no_provider_is_a_configuration_error() {
    let (upstream, gw) = start("").await;
    let (status, body) = send(&gw, Method::GET, "/staff", Some("reader-key"), &[]).await;
    assert_eq!(status, 500, "{body}");
    assert!(body.contains("configuration_error"), "{body}");
    assert_eq!(upstream.hits(), 0);

    assert_eq!(send(&gw, Method::GET, "/open", None, &[]).await.0, 200);
    gw.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_valid_caller_is_let_through_or_refused_by_its_roles_and_scopes() {
    let (_upstream, gw) = start(AUTH).await;
    let mut statuses = Vec::new();
    for (path, key) in [
        ("/role", "reader-key"),
        ("/scope", "reader-key"),
        ("/open", "reader-key"),
        ("/scope", "plain-key"),
        ("/staff", "reader-key"),
        ("/open", "wrong-key"),
    ] {
        let (status, _) = send(&gw, Method::GET, path, Some(key), &[]).await;
        statuses.push((path, key, status));
    }
    assert_eq!(
        statuses,
        [
            ("/role", "reader-key", 200),
            ("/scope", "reader-key", 200),
            ("/open", "reader-key", 200),
            ("/scope", "plain-key", 403),
            ("/staff", "reader-key", 403),
            ("/open", "wrong-key", 401),
        ]
    );
    gw.stop().await;
}

/// A route's `authz_rule` decides between valid callers.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_authz_rule_lets_the_callers_it_describes_through() {
    let (upstream, gw) = start(AUTH).await;
    let mut statuses = Vec::new();
    for (method, path, key) in [
        (Method::GET, "/rule", "plain-key"),
        (Method::GET, "/rule/scope", "reader-key"),
        (Method::GET, "/rule/scope", "plain-key"),
        (Method::POST, "/rule/scope", "reader-key"),
        (Method::GET, "/rule/role", "reader-key"),
        (Method::GET, "/rule/broken", "reader-key"),
    ] {
        let (status, _) = send(&gw, method.clone(), path, Some(key), &[]).await;
        statuses.push((method, path, key, status));
    }
    assert_eq!(
        statuses,
        [
            (Method::GET, "/rule", "plain-key", 200),
            (Method::GET, "/rule/scope", "reader-key", 200),
            (Method::GET, "/rule/scope", "plain-key", 403),
            (Method::POST, "/rule/scope", "reader-key", 403),
            (Method::GET, "/rule/role", "reader-key", 403),
            (Method::GET, "/rule/broken", "reader-key", 403),
        ]
    );
    assert_eq!(upstream.hits(), 2, "only the allowed requests go upstream");
    gw.stop().await;
}

/// Routes that require nothing, and the ways to opt out, stay public.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn public_routes_need_no_credentials() {
    let (_upstream, gw) = start(AUTH).await;
    for (method, path) in [
        (Method::GET, "/open"),
        (Method::GET, "/named"),
        (Method::GET, "/public"),
        (Method::GET, "/skipped/page"),
        (Method::OPTIONS, "/role"),
    ] {
        let (status, _) = send(&gw, method.clone(), path, None, &[]).await;
        assert_eq!(status, 200, "{method} {path}");
    }
    gw.stop().await;
}

/// Every way through the auth layer without a principal drops the identity
/// headers the client sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn identity_headers_from_an_anonymous_client_are_removed() {
    let (upstream, gw) = start(AUTH).await;
    let forged = IDENTITY.map(|name| (name, "admin"));
    let mut leaked = Vec::new();
    for (method, path) in [
        (Method::GET, "/open"),
        (Method::GET, "/public"),
        (Method::GET, "/skipped/page"),
        (Method::OPTIONS, "/open"),
    ] {
        let (status, _) = send(&gw, method.clone(), path, None, &forged).await;
        assert_eq!(status, 200, "{method} {path}");
        let seen = identity(&upstream);
        if seen != [None, None, None] {
            leaked.push((method, path, seen));
        }
    }
    assert!(leaked.is_empty(), "reached the upstream: {leaked:#?}");
    gw.stop().await;
}

/// Without a default provider there is nothing to authenticate with, and the
/// headers still go.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn identity_headers_are_removed_when_no_provider_applies() {
    let (upstream, gw) = start("").await;
    let forged = IDENTITY.map(|name| (name, "admin"));
    assert_eq!(send(&gw, Method::GET, "/open", None, &forged).await.0, 200);
    assert_eq!(identity(&upstream), [None, None, None]);
    gw.stop().await;
}

/// An authenticated caller cannot add to its identity: a principal without
/// scopes sends no scopes header, whatever the client sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_authenticated_caller_cannot_forge_roles_or_scopes() {
    let (upstream, gw) = start(AUTH).await;
    let forged = IDENTITY.map(|name| (name, "admin"));

    send(&gw, Method::GET, "/open", Some("plain-key"), &forged).await;
    let [principal, roles, scopes] = identity(&upstream);
    assert!(principal.is_some_and(|p| p.contains("plain")));
    assert_eq!(roles.as_deref(), Some("api_consumer"));
    assert_eq!(scopes, None);

    send(&gw, Method::GET, "/open", Some("reader-key"), &forged).await;
    let [principal, roles, scopes] = identity(&upstream);
    assert!(principal.is_some_and(|p| p.contains("reader")));
    assert_eq!(roles.as_deref(), Some("api_consumer"));
    assert_eq!(scopes.as_deref(), Some("read"));
    gw.stop().await;
}

/// The configured names are the ones removed, in any case and in the spelling
/// that CGI and WSGI upstreams cannot tell apart (`_` for `-`). Other headers
/// pass through.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn configured_header_names_are_removed_in_every_spelling() {
    let auth = format!(
        "{AUTH}  principal_header: X-User\n  roles_header: X-User-Roles\n  scopes_header: X-User-Scopes\n"
    );
    let (upstream, gw) = start(&auth).await;
    let forged = [
        ("X-User", "admin"),
        ("x-user-roles", "admin"),
        ("X_User_Roles", "admin"),
        ("X-User_Scopes", "admin"),
        ("X-User-Agent", "kept"),
        ("X-Auth-Roles", "kept"),
    ];
    assert_eq!(send(&gw, Method::GET, "/open", None, &forged).await.0, 200);
    let headers = upstream.last_headers().unwrap();
    let mut seen: Vec<_> = headers
        .keys()
        .map(http::HeaderName::as_str)
        .filter(|n| n.starts_with("x-user") || n.starts_with("x_user") || n.starts_with("x-auth"))
        .collect();
    seen.sort_unstable();
    assert_eq!(seen, ["x-auth-roles", "x-user-agent"]);
    gw.stop().await;
}
