//! Rhai authorization rules, through the public `AuthzEvaluator`.

use octopus_auth::{AuthzDecision, AuthzEvaluator, Principal, RouteAuthzContext};
use octopus_config::types::AuthzConfig;
use serde_json::json;
use std::collections::HashMap;

/// `editor` and `user` roles, `read` and `reports` scopes.
fn principal() -> Principal {
    Principal {
        id: "u-1".into(),
        name: "Ada".into(),
        roles: vec!["editor".into(), "user".into()],
        scopes: vec!["read".into(), "reports".into()],
        provider: "test".into(),
        attributes: HashMap::from([
            ("tenant".into(), json!("acme")),
            ("email_verified".into(), json!(true)),
            ("level".into(), json!(3)),
            ("score".into(), json!(1.5)),
            ("teams".into(), json!(["core", "docs"])),
            ("org".into(), json!({"plan": "pro"})),
            ("manager".into(), json!(null)),
        ]),
    }
}

fn with_roles(roles: &[&str]) -> Principal {
    Principal {
        roles: roles.iter().map(ToString::to_string).collect(),
        ..principal()
    }
}

async fn route_rule_for(
    principal: &Principal,
    rule: &str,
    method: &str,
    path: &str,
) -> AuthzDecision {
    let route = RouteAuthzContext {
        require_roles: vec![],
        require_scopes: vec![],
        custom_rule: Some(rule.into()),
    };
    AuthzEvaluator::from_config(&AuthzConfig::default())
        .unwrap()
        .evaluate(
            principal,
            &route,
            method,
            path,
            &HashMap::new(),
            "up",
            &HashMap::new(),
        )
        .await
        .unwrap()
}

async fn route_rule(rule: &str) -> AuthzDecision {
    route_rule_for(&principal(), rule, "GET", "/reports/7").await
}

/// Each rule must give the listed result, without an evaluation error.
async fn assert_rules(cases: &[(&str, bool)]) {
    let mut wrong = Vec::new();
    for (rule, allowed) in cases {
        let decision = route_rule(rule).await;
        let as_expected = match &decision {
            AuthzDecision::Allow => *allowed,
            AuthzDecision::Deny(reason) => !allowed && !reason.contains("error"),
        };
        if !as_expected {
            wrong.push((*rule, *allowed, decision));
        }
    }
    assert!(wrong.is_empty(), "(rule, should allow, got): {wrong:#?}");
}

/// Each rule must be refused because it could not be evaluated.
async fn assert_errors(rules: &[&str]) {
    let mut wrong = Vec::new();
    for rule in rules {
        let decision = route_rule(rule).await;
        if !matches!(&decision, AuthzDecision::Deny(reason) if reason.contains("error")) {
            wrong.push((*rule, decision));
        }
    }
    assert!(wrong.is_empty(), "(rule, got): {wrong:#?}");
}

#[tokio::test]
async fn literal_rules() {
    assert_rules(&[("true", true), ("false", false)]).await;
}

#[tokio::test]
async fn role_helpers() {
    assert_rules(&[
        (r#"has_role("editor")"#, true),
        (r#"has_role("admin")"#, false),
        (r#"has_role("EDITOR")"#, false),
        (r#"has_role("edit")"#, false),
        (r#"has_any_role(["admin", "user"])"#, true),
        (r#"has_any_role(["admin", "owner"])"#, false),
        ("has_any_role([])", false),
        (r#"has_all_roles(["editor", "user"])"#, true),
        (r#"has_all_roles(["editor", "admin"])"#, false),
        ("has_all_roles([])", true),
        // An element that is not a string is a role nobody has.
        ("has_any_role([1, true])", false),
        (r#"has_all_roles(["editor", 1])"#, false),
    ])
    .await;
}

#[tokio::test]
async fn scope_helper() {
    assert_rules(&[
        (r#"has_scope("read")"#, true),
        (r#"has_scope("write")"#, false),
        // Roles and scopes are separate.
        (r#"has_scope("editor")"#, false),
        (r#"has_role("read")"#, false),
    ])
    .await;
}

/// A helper answers for the principal of its own request, on one evaluator.
#[tokio::test]
async fn helpers_follow_the_principal() {
    let rule = r#"has_role("admin")"#;
    for (roles, allowed) in [
        (vec!["admin"], true),
        (vec![], false),
        (vec!["admin"], true),
    ] {
        let decision = route_rule_for(&with_roles(&roles), rule, "GET", "/").await;
        assert_eq!(decision == AuthzDecision::Allow, allowed, "{roles:?}");
    }
}

#[tokio::test]
async fn helpers_work_inside_rule_functions_and_closures() {
    assert_rules(&[
        (
            r#"fn staff() { has_role("admin") || has_role("editor") } staff()"#,
            true,
        ),
        (r#"["admin", "user"].some(|r| has_role(r))"#, true),
        (r#"["admin", "user"].all(|r| has_role(r))"#, false),
    ])
    .await;
}

#[tokio::test]
async fn request_fields() {
    assert_rules(&[
        (r#"request.method == "GET""#, true),
        (r#"request.method == "POST""#, false),
        (r#"request.path == "/reports/7""#, true),
        (r#"request.path == "/other""#, false),
        (r#"request.path.starts_with("/reports/")"#, true),
        (r#"request.path.starts_with("/admin/")"#, false),
    ])
    .await;
}

#[tokio::test]
async fn principal_fields() {
    assert_rules(&[
        (r#"principal.id == "u-1""#, true),
        (r#"principal.name == "Ada""#, true),
        (r#"principal.id == "u-2""#, false),
        (r#"principal.roles.contains("editor")"#, true),
        (r#""admin" in principal.roles"#, false),
        (r#"principal.scopes.contains("read")"#, true),
        ("principal.scopes.len() == 2", true),
    ])
    .await;
}

/// Attributes keep the type they have in the token.
#[tokio::test]
async fn principal_attributes() {
    assert_rules(&[
        (r#"principal.attributes.tenant == "acme""#, true),
        (r#"principal.attributes.contains("tenant")"#, true),
        (r#"principal.attributes.contains("suspended")"#, false),
        (
            r#"principal.attributes.get("email_verified") == true"#,
            true,
        ),
        (r#"principal.attributes.get("missing") == true"#, false),
        ("principal.attributes.email_verified", true),
        ("principal.attributes.level >= 3", true),
        ("principal.attributes.level > 3", false),
        ("principal.attributes.score > 1.0", true),
        (r#"principal.attributes.teams.contains("docs")"#, true),
        (r#"principal.attributes.teams.contains("ops")"#, false),
        (r#"principal.attributes.org.plan == "pro""#, true),
        ("principal.attributes.manager == ()", true),
    ])
    .await;
}

/// The rules in the documentation, with the callers they describe.
#[tokio::test]
async fn documented_route_rules() {
    let reports = r#"has_role("admin") || (has_scope("reports") && request.method == "GET")"#;
    let no_delete = r#"has_role("admin") && request.method != "DELETE""#;
    let admin = with_roles(&["admin"]);
    let caller = principal();
    for (rule, principal, method, allowed) in [
        (reports, &admin, "POST", true),
        (reports, &caller, "GET", true),
        (reports, &caller, "POST", false),
        (no_delete, &admin, "POST", true),
        (no_delete, &admin, "DELETE", false),
        (no_delete, &caller, "GET", false),
    ] {
        let decision = route_rule_for(principal, rule, method, "/x").await;
        assert_eq!(
            decision == AuthzDecision::Allow,
            allowed,
            "{rule} for {:?} {method}: {decision:?}",
            principal.roles
        );
    }
}

#[tokio::test]
async fn malformed_rules_deny() {
    assert_errors(&[
        "",
        "has_role(",
        "true true",
        "unknown_variable",
        "unknown_function()",
        "has_role(1)",
        "has_role()",
        r#"has_any_role("editor")"#,
        // The rule must be a boolean, not something that looks true.
        "1",
        r#""true""#,
        "()",
        "principal",
        // Not available to Rhai rules.
        r#"request.headers.get("x-forwarded-for") == "10.0.0.1""#,
    ])
    .await;
}

#[tokio::test]
async fn runaway_rules_deny() {
    let deep = format!("{}true{}", "(".repeat(200), ")".repeat(200));
    assert_errors(&[
        "loop {}",
        "let n = 0; while true { n += 1; } true",
        "fn f() { f() } f()",
        "let s = \"x\"; loop { s += s; }",
        "let a = [1]; loop { a.append(a); }",
        "let a = []; a.pad(1000000000, 0); true",
        "let b = blob(1000000000); true",
        "let m = #{}; for i in 0..100000 { m[`k${i}`] = i; } true",
        &deep,
    ])
    .await;
}

/// A misspelled field is an error. As a missing value it would make a
/// `deny` rule false, and so let through what the rule is meant to refuse.
#[tokio::test]
async fn unknown_fields_deny() {
    assert_errors(&[
        r#"request.paht == "/internal""#,
        r#"principal.role == "admin""#,
        "principal.attributes.suspended == true",
    ])
    .await;
    let config = one_rule(r#"request.paht == "/internal""#, Some("deny"));
    assert!(matches!(
        global(&config, &principal(), "GET", "/internal").await,
        AuthzDecision::Deny(_)
    ));
}

/// A rule cannot change the principal that a later rule sees.
#[tokio::test]
async fn a_rule_cannot_change_the_principal() {
    let config: AuthzConfig = serde_json::from_value(json!({
        "engine": "rhai",
        "global_rules": [
            {"name": "write", "rule": "principal.roles.push(\"admin\"); true"},
            {"name": "read", "rule": "principal.roles.contains(\"admin\") || has_role(\"admin\")"},
        ],
    }))
    .unwrap();
    assert!(matches!(
        global(&config, &principal(), "GET", "/").await,
        AuthzDecision::Deny(reason) if reason.contains("'read'")
    ));
}

async fn global(
    config: &AuthzConfig,
    principal: &Principal,
    method: &str,
    path: &str,
) -> AuthzDecision {
    let route = RouteAuthzContext {
        require_roles: vec![],
        require_scopes: vec![],
        custom_rule: None,
    };
    AuthzEvaluator::from_config(config)
        .unwrap()
        .evaluate(
            principal,
            &route,
            method,
            path,
            &HashMap::new(),
            "up",
            &HashMap::new(),
        )
        .await
        .unwrap()
}

/// One global rule with the given action (`None`: the default).
fn one_rule(rule: &str, action: Option<&str>) -> AuthzConfig {
    let mut entry = json!({"name": "the-rule", "rule": rule});
    if let Some(action) = action {
        entry["action"] = json!(action);
    }
    serde_json::from_value(json!({"engine": "rhai", "global_rules": [entry]})).unwrap()
}

#[tokio::test]
async fn a_global_allow_rule_must_hold() {
    for action in [None, Some("allow")] {
        let config = one_rule(r#"request.path != "/internal""#, action);
        assert_eq!(
            global(&config, &principal(), "GET", "/public").await,
            AuthzDecision::Allow
        );
        assert_eq!(
            global(&config, &principal(), "GET", "/internal").await,
            AuthzDecision::Deny("Not allowed by rule 'the-rule'".into())
        );
    }
}

/// Whatever its action, a rule that cannot be evaluated refuses the request.
#[tokio::test]
async fn a_broken_global_rule_denies_for_every_action() {
    for action in ["allow", "deny"] {
        for rule in ["has_role(", "unknown_function()", "1", "loop {}"] {
            let decision = global(&one_rule(rule, Some(action)), &principal(), "GET", "/").await;
            assert!(
                matches!(decision, AuthzDecision::Deny(_)),
                "{action}: {rule}"
            );
        }
    }
}

/// One of the repository's example configs, with variables that have no
/// default filled in.
fn example(file: &str) -> octopus_config::Config {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(file);
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path:?}: {e}"));
    let mut filled = String::new();
    let mut rest = text.as_str();
    while let Some(start) = rest.find("${") {
        let end = start + rest[start..].find('}').expect("a closing brace") + 1;
        filled.push_str(&rest[..start]);
        let variable = &rest[start..end];
        filled.push_str(if variable.contains(":-") {
            variable
        } else {
            "1"
        });
        rest = &rest[end..];
    }
    filled.push_str(rest);
    octopus_config::load_from_str(&filled, octopus_config::ConfigFormat::Yaml)
        .unwrap_or_else(|e| panic!("{file}: {e}"))
}

/// The example configs with authorization rules.
const EXAMPLES: [&str; 3] = [
    "config.middleware.example.yaml",
    "config.production.example.yaml",
    "config.security.example.yaml",
];

#[tokio::test]
async fn example_config_route_rules() {
    let mut seen = Vec::new();
    for file in EXAMPLES {
        for route in example(file).routes {
            let Some(rule) = route.authz_rule else {
                continue;
            };
            seen.push(file);
            let mut allowed = Vec::new();
            for roles in [
                &["user"][..],
                &["admin"],
                &["super-admin"],
                &["admin", "super-admin"],
            ] {
                for method in ["GET", "POST", "DELETE"] {
                    match route_rule_for(&with_roles(roles), &rule, method, "/api/admin/x").await {
                        AuthzDecision::Allow => {
                            allowed.push(format!("{} {method}", roles.join("+")))
                        }
                        AuthzDecision::Deny(reason) => {
                            assert!(!reason.contains("error"), "{file}: {rule}: {reason}");
                        }
                    }
                }
            }
            let expected: &[&str] = if file == "config.security.example.yaml" {
                &[
                    "admin GET",
                    "admin POST",
                    "super-admin GET",
                    "super-admin POST",
                    "super-admin DELETE",
                    "admin+super-admin GET",
                    "admin+super-admin POST",
                    "admin+super-admin DELETE",
                ]
            } else {
                &[
                    "admin GET",
                    "admin+super-admin GET",
                    "admin+super-admin POST",
                    "admin+super-admin DELETE",
                ]
            };
            assert_eq!(allowed, expected, "{file}: {rule}");
        }
    }
    assert_eq!(seen, EXAMPLES, "each example has one authz_rule");
}

/// The Rhai global rules of the examples let an ordinary caller through and
/// refuse the one they are about.
#[tokio::test]
async fn example_config_global_rules() {
    let suspended = Principal {
        attributes: HashMap::from([("suspended".into(), json!(true))]),
        ..with_roles(&["user"])
    };
    let user = with_roles(&["user"]);
    let service = with_roles(&["service"]);
    for file in [
        "config.production.example.yaml",
        "config.security.example.yaml",
    ] {
        let mut authz = example(file).auth.authz;
        // Without the policy server: only the rules Rhai decides.
        let engine = authz.engine.clone();
        authz.opa = None;
        authz.global_rules.retain(|rule| {
            rule.engine.as_ref().unwrap_or(&engine) == &octopus_config::types::AuthzEngine::Rhai
        });
        assert!(!authz.global_rules.is_empty(), "{file}");

        for (who, principal, path, allowed) in [
            ("user", &user, "/api/users/1", true),
            ("service", &service, "/api/users/1", true),
            ("service", &service, "/internal/jobs", true),
            ("suspended", &suspended, "/api/users/1", false),
        ] {
            let decision = global(&authz, principal, "GET", path).await;
            assert_eq!(
                decision == AuthzDecision::Allow,
                allowed,
                "{file}: {who} {path}: {decision:?}"
            );
        }
        if file == "config.security.example.yaml" {
            let decision = global(&authz, &user, "GET", "/internal/jobs").await;
            assert!(matches!(decision, AuthzDecision::Deny(_)), "{file}");
        }
    }
}

/// `action: deny` refuses the requests its expression describes.
#[tokio::test]
async fn a_global_deny_rule_refuses_what_it_matches() {
    let config = one_rule(r#"request.path == "/internal""#, Some("deny"));
    assert_eq!(
        global(&config, &principal(), "GET", "/internal").await,
        AuthzDecision::Deny("Denied by global rule 'the-rule'".into())
    );
    assert_eq!(
        global(&config, &principal(), "GET", "/public").await,
        AuthzDecision::Allow
    );
}

#[tokio::test]
async fn every_global_rule_can_refuse() {
    let config: AuthzConfig = serde_json::from_value(json!({
        "engine": "rhai",
        "global_rules": [
            {"name": "readers", "rule": "has_scope(\"read\")"},
            {"name": "internal", "rule": "request.path == \"/internal\"", "action": "deny"},
            {"name": "get-only", "rule": "request.method == \"GET\""},
        ],
    }))
    .unwrap();
    let caller = principal();
    let stranger = Principal {
        scopes: vec![],
        ..principal()
    };
    for (principal, method, path, refused_by) in [
        (&caller, "GET", "/x", None),
        (&stranger, "GET", "/x", Some("'readers'")),
        (&caller, "GET", "/internal", Some("'internal'")),
        (&caller, "POST", "/x", Some("'get-only'")),
    ] {
        let decision = global(&config, principal, method, path).await;
        match refused_by {
            None => assert_eq!(decision, AuthzDecision::Allow),
            Some(name) => assert!(
                matches!(&decision, AuthzDecision::Deny(reason) if reason.contains(name)),
                "{method} {path}: {decision:?}"
            ),
        }
    }
}

/// A policy server that gives every request the same answer.
async fn policy_server(result: bool) -> std::net::SocketAddr {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut request = Vec::new();
            let mut chunk = [0; 4096];
            // The body is JSON and ends the request.
            while !request.ends_with(b"}}") && !request.ends_with(b"}}}") {
                match stream.read(&mut chunk).await {
                    Ok(n) if n > 0 => request.extend_from_slice(&chunk[..n]),
                    _ => break,
                }
            }
            let body = format!(r#"{{"result":{result}}}"#);
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes()).await;
        }
    });
    addr
}

/// `action` is for Rhai expressions. What OPA refuses stays refused, and what
/// it allows stays allowed.
#[tokio::test]
async fn the_action_does_not_change_an_opa_decision() {
    for action in ["allow", "deny"] {
        for result in [true, false] {
            let addr = policy_server(result).await;
            let config: AuthzConfig = serde_json::from_value(json!({
                "engine": "opa",
                "opa": {"endpoint": format!("http://{addr}/v1/data/allow"), "timeout": "5s"},
                "global_rules": [{"name": "policy", "rule": "data.allow", "action": action}],
            }))
            .unwrap();
            let decision = global(&config, &principal(), "GET", "/").await;
            assert_eq!(
                decision == AuthzDecision::Allow,
                result,
                "{action}, OPA says {result}: {decision:?}"
            );
        }
    }
}
