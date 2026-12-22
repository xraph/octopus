//! The verified claims of a token are the principal's attributes, so an
//! authorization rule can read them, with the `jwt` and the `oidc` provider.

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
use octopus_auth::{
    AuthProviderInstance, AuthRequest, AuthResult, AuthzDecision, AuthzEvaluator, JwtProvider,
    OidcProvider, Principal, RouteAuthzContext,
};
use octopus_config::types::AuthzConfig;
use serde_json::{json, Value};
use std::collections::HashMap;
use wiremock::matchers::path;
use wiremock::{Mock, MockServer, ResponseTemplate};

const SECRET: &str = "a-secret-for-tests";

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// Claims of every JSON type, on top of the registered ones.
fn claims(issuer: &str) -> Value {
    json!({
        "sub": "u-1",
        "exp": now() + 600,
        "iss": issuer,
        "name": "Ada",
        "roles": ["editor"],
        "scope": "read write",
        "suspended": true,
        "level": 3,
        "score": 1.5,
        "tenant": "acme",
        "groups": ["core", "docs"],
        "org": {"plan": "pro"},
        "manager": null,
        "https://example.com/region": "eu",
    })
}

async fn authenticate(provider: &dyn AuthProviderInstance, token: &str) -> AuthResult {
    let mut headers = http::HeaderMap::new();
    headers.insert("authorization", format!("Bearer {token}").parse().unwrap());
    provider
        .authenticate(&AuthRequest {
            headers: &headers,
            method: &http::Method::GET,
            uri: &http::Uri::from_static("/"),
            tls_client_cn: None,
        })
        .await
        .unwrap()
}

async fn principal(provider: &dyn AuthProviderInstance, token: &str) -> Principal {
    match authenticate(provider, token).await {
        AuthResult::Authenticated(principal) => principal,
        other => panic!("not authenticated: {other:?}"),
    }
}

fn jwt_provider() -> JwtProvider {
    let config = serde_json::from_value(json!({"secret": SECRET})).unwrap();
    JwtProvider::from_config("tokens", &config).unwrap()
}

fn sign(claims: &Value) -> String {
    let key = EncodingKey::from_secret(SECRET.as_bytes());
    encode(&Header::new(Algorithm::HS256), claims, &key).unwrap()
}

/// An OIDC issuer that publishes one ES256 key.
struct Issuer {
    server: MockServer,
    key: rcgen::KeyPair,
}

impl Issuer {
    async fn start() -> Self {
        let server = MockServer::start().await;
        let key = rcgen::KeyPair::generate().unwrap();
        // An uncompressed point: 0x04, then x and y.
        let (x, y) = key.public_key_raw()[1..].split_at(32);
        let jwk = json!({
            "kid": "k1", "kty": "EC", "alg": "ES256", "crv": "P-256",
            "x": URL_SAFE_NO_PAD.encode(x), "y": URL_SAFE_NO_PAD.encode(y),
        });
        for (at, body) in [
            (
                "/.well-known/openid-configuration",
                json!({"issuer": server.uri(), "jwks_uri": format!("{}/jwks", server.uri())}),
            ),
            ("/jwks", json!({"keys": [jwk]})),
        ] {
            Mock::given(path(at))
                .respond_with(ResponseTemplate::new(200).set_body_json(body))
                .mount(&server)
                .await;
        }
        Self { server, key }
    }

    async fn provider(&self) -> OidcProvider {
        let config = serde_json::from_value(json!({"issuer_url": self.server.uri()})).unwrap();
        OidcProvider::from_config("sso", &config).await.unwrap()
    }

    fn sign(&self, claims: &Value) -> String {
        let key = EncodingKey::from_ec_pem(self.key.serialize_pem().as_bytes()).unwrap();
        let mut header = Header::new(Algorithm::ES256);
        header.kid = Some("k1".into());
        encode(&header, claims, &key).unwrap()
    }
}

async fn decide(principal: &Principal, rule: &str) -> AuthzDecision {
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
            "GET",
            "/",
            &HashMap::new(),
            "up",
            &HashMap::new(),
        )
        .await
        .unwrap()
}

/// Rules that hold for [`claims`] only if each claim keeps its JSON type.
async fn assert_rules_see_the_claims(principal: &Principal) {
    let mut refused = Vec::new();
    for rule in [
        r#"principal.attributes.get("suspended") == true"#,
        "principal.attributes.level >= 3 && principal.attributes.level < 4",
        "principal.attributes.score > 1.0",
        r#"principal.attributes.tenant == "acme""#,
        r#"principal.attributes.groups.contains("docs")"#,
        r#"principal.attributes.org.plan == "pro""#,
        "principal.attributes.manager == ()",
        r#"principal.attributes["https://example.com/region"] == "eu""#,
        r#"principal.attributes.sub == principal.id"#,
        r#"!principal.attributes.contains("email")"#,
    ] {
        if let AuthzDecision::Deny(reason) = decide(principal, rule).await {
            refused.push(format!("{rule}: {reason}"));
        }
    }
    assert!(refused.is_empty(), "{refused:#?}");
}

/// The attributes are the claims, no more and no less, and the rest of the
/// principal is what it was.
fn assert_built_from(principal: &Principal, claims: &Value) {
    assert_eq!(
        serde_json::to_value(&principal.attributes).unwrap(),
        *claims
    );
    assert_eq!(principal.id, "u-1");
    assert_eq!(principal.name, "Ada");
    assert_eq!(principal.roles, ["editor"]);
    assert_eq!(principal.scopes, ["read", "write"]);
}

#[tokio::test]
async fn jwt_claims_reach_a_rule_with_their_type() {
    let claims = claims("https://issuer.example.com");
    let principal = principal(&jwt_provider(), &sign(&claims)).await;
    assert_built_from(&principal, &claims);
    assert_rules_see_the_claims(&principal).await;
}

#[tokio::test]
async fn oidc_claims_reach_a_rule_with_their_type() {
    let issuer = Issuer::start().await;
    let claims = claims(&issuer.server.uri());
    let principal = principal(&issuer.provider().await, &issuer.sign(&claims)).await;
    assert_built_from(&principal, &claims);
    assert_rules_see_the_claims(&principal).await;
}

/// Tokens that were refused still are: a bad signature, an expired token, no
/// subject, and a claim of the wrong type.
#[tokio::test]
async fn invalid_tokens_are_refused() {
    let issuer = Issuer::start().await;
    let oidc = issuer.provider().await;
    let jwt = jwt_provider();
    let good = claims(&issuer.server.uri());
    let with = |key: &str, value: Value| {
        let mut claims = good.clone();
        claims[key] = value;
        claims
    };
    let mut no_subject = good.clone();
    no_subject.as_object_mut().unwrap().remove("sub");

    for (what, claims) in [
        ("expired", with("exp", json!(now() - 600))),
        ("no subject", no_subject),
        ("roles is a string", with("roles", json!("admin"))),
        ("scope is an array", with("scope", json!(["read"]))),
    ] {
        for (provider, token) in [
            (&jwt as &dyn AuthProviderInstance, sign(&claims)),
            (&oidc, issuer.sign(&claims)),
        ] {
            let result = authenticate(provider, &token).await;
            assert!(
                matches!(result, AuthResult::Failed(_)),
                "{}: {what}: {result:?}",
                provider.name()
            );
        }
    }

    for provider in [&jwt as &dyn AuthProviderInstance, &oidc] {
        let mut token = if provider.name() == "tokens" {
            sign(&good)
        } else {
            issuer.sign(&good)
        };
        let signature = token.rfind('.').unwrap() + 1;
        let flipped = if token[signature..].starts_with('A') {
            "B"
        } else {
            "A"
        };
        token.replace_range(signature..=signature, flipped);
        let result = authenticate(provider, &token).await;
        assert!(
            matches!(result, AuthResult::Failed(_)),
            "{}: bad signature: {result:?}",
            provider.name()
        );
    }
}

/// A token can carry more text than a rule may build itself (a long list of
/// groups, say). That must not make the rule fail, which would refuse the
/// caller.
#[tokio::test]
async fn a_token_with_large_claims_does_not_break_rules() {
    let groups: Vec<String> = (0..200)
        .map(|n| format!("6f0c2f4e-9a53-4c35-8b1e-{n:012}"))
        .collect();
    let mut claims = claims("https://issuer.example.com");
    claims["groups"] = json!(groups);
    claims["bio"] = json!("x".repeat(5000));
    claims["suspended"] = json!(false);
    let principal = principal(&jwt_provider(), &sign(&claims)).await;

    let mut refused = Vec::new();
    for rule in [
        r#"principal.attributes.get("suspended") != true"#,
        r#"!principal.attributes.contains("banned")"#,
        r#"principal.attributes.groups.contains("6f0c2f4e-9a53-4c35-8b1e-000000000199")"#,
        "principal.attributes.bio.len() == 5000",
        r#"principal.roles.contains("editor")"#,
        r#"has_role("editor")"#,
    ] {
        if let AuthzDecision::Deny(reason) = decide(&principal, rule).await {
            refused.push(format!("{rule}: {reason}"));
        }
    }
    assert!(refused.is_empty(), "{refused:#?}");

    // The limit still holds for what a rule builds.
    let doubling = r#"let s = "xxxxxxxx"; for i in 0..30 { s += s; } true"#;
    assert!(matches!(
        decide(&principal, doubling).await,
        AuthzDecision::Deny(reason) if reason.contains("Length of string")
    ));
}
