//! What the registry's cache of successful sign-ins may answer for: only a
//! request that the provider itself would judge the same way.

use http::{HeaderMap, HeaderName, HeaderValue, Method, Uri};
use octopus_auth::{
    ApiKeyProvider, AuthProviderInstance, AuthProviderRegistry, AuthRequest, AuthResult,
    ConventionAuthProvider, ForwardAuthProvider, IntrospectionProvider, JwtProvider, MtlsProvider,
};
use octopus_router::{BackendStrategy, Convention, LabelRole};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use wiremock::matchers::{body_string_contains, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const TTL: Duration = Duration::from_secs(60);

/// A request as the gateway hands it to the registry.
#[derive(Clone)]
struct Call {
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    client_cn: Option<&'static str>,
}

fn get(uri: &str) -> Call {
    Call {
        method: Method::GET,
        uri: uri.parse().unwrap(),
        headers: HeaderMap::new(),
        client_cn: None,
    }
}

impl Call {
    fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.insert(
            name.parse::<HeaderName>().unwrap(),
            HeaderValue::from_str(value).unwrap(),
        );
        self
    }

    fn cert(mut self, cn: &'static str) -> Self {
        self.client_cn = Some(cn);
        self
    }

    fn method(mut self, method: Method) -> Self {
        self.method = method;
        self
    }

    /// Who `provider` says the caller is; `Err` when it refuses.
    async fn ask(
        &self,
        registry: &AuthProviderRegistry,
        provider: &str,
    ) -> Result<String, &'static str> {
        let req = AuthRequest {
            headers: &self.headers,
            method: &self.method,
            uri: &self.uri,
            tls_client_cn: self.client_cn,
        };
        match registry.authenticate(provider, &req).await.unwrap() {
            AuthResult::Authenticated(principal) => Ok(principal.id),
            AuthResult::Unauthenticated => Err("no credentials"),
            AuthResult::Failed(_) => Err("refused"),
        }
    }
}

fn config<T: DeserializeOwned>(value: Value) -> T {
    serde_json::from_value(value).unwrap()
}

fn registry_for(
    ttl: Duration,
    providers: Vec<Arc<dyn AuthProviderInstance>>,
) -> AuthProviderRegistry {
    let registry = AuthProviderRegistry::new(None, ttl);
    for provider in providers {
        registry.register(provider.name().to_string(), provider);
    }
    registry
}

fn api_keys() -> Arc<dyn AuthProviderInstance> {
    Arc::new(ApiKeyProvider::from_config(
        "keys",
        &config(json!({
            "header_name": "X-API-Key",
            "keys": [{"key": "k-ada", "name": "ada"}, {"key": "k-bob", "name": "bob"}],
        })),
    ))
}

fn jwt(name: &str, secret: &str, header_name: &str) -> Arc<dyn AuthProviderInstance> {
    Arc::new(
        JwtProvider::from_config(
            name,
            &config(json!({"secret": secret, "header_name": header_name})),
        )
        .unwrap(),
    )
}

fn token(sub: &str, secret: &str) -> String {
    jsonwebtoken::encode(
        &jsonwebtoken::Header::default(),
        &json!({"sub": sub, "exp": 4_102_444_800_u64}),
        &jsonwebtoken::EncodingKey::from_secret(secret.as_bytes()),
    )
    .unwrap()
}

/// `authorization` is the same on every request, as with a shared login for a
/// proxy in front of the gateway.
#[tokio::test]
async fn an_api_key_is_checked_whatever_the_authorization_header() {
    let registry = registry_for(TTL, vec![api_keys()]);
    let call = get("/").header("authorization", "Basic c2hhcmVk");

    let ada = call.clone().header("x-api-key", "k-ada");
    assert_eq!(ada.ask(&registry, "keys").await.unwrap(), "apikey:ada");

    let bob = call.clone().header("x-api-key", "k-bob");
    assert_eq!(bob.ask(&registry, "keys").await.unwrap(), "apikey:bob");
    let wrong = call.clone().header("x-api-key", "nope");
    assert_eq!(wrong.ask(&registry, "keys").await, Err("refused"));
    assert_eq!(call.ask(&registry, "keys").await, Err("no credentials"));
}

#[tokio::test]
async fn an_api_key_is_checked_whatever_the_client_certificate() {
    let registry = registry_for(TTL, vec![api_keys()]);
    let call = get("/").cert("edge-proxy");

    let ada = call.clone().header("x-api-key", "k-ada");
    assert_eq!(ada.ask(&registry, "keys").await.unwrap(), "apikey:ada");

    let bob = call.clone().header("x-api-key", "k-bob");
    assert_eq!(bob.ask(&registry, "keys").await.unwrap(), "apikey:bob");
    let wrong = call.clone().header("x-api-key", "nope");
    assert_eq!(wrong.ask(&registry, "keys").await, Err("refused"));
    assert_eq!(call.ask(&registry, "keys").await, Err("no credentials"));
}

#[tokio::test]
async fn a_client_certificate_is_checked_whatever_the_authorization_header() {
    let mtls = MtlsProvider::from_config("mtls", &config(json!({"client_ca_file": "ca.pem"})));
    let registry = registry_for(TTL, vec![Arc::new(mtls)]);
    let call = get("/").header("authorization", "Basic c2hhcmVk");

    let ada = call.clone().cert("ada");
    assert_eq!(ada.ask(&registry, "mtls").await.unwrap(), "mtls:ada");

    let bob = call.clone().cert("bob");
    assert_eq!(bob.ask(&registry, "mtls").await.unwrap(), "mtls:bob");
    assert_eq!(call.ask(&registry, "mtls").await, Err("refused"));
}

#[tokio::test]
async fn a_token_in_a_header_of_its_own_is_checked() {
    let registry = registry_for(TTL, vec![jwt("jwt", "s1", "X-Token")]);
    let call = get("/").header("authorization", "Basic c2hhcmVk");

    let ada = call.clone().header("x-token", &token("ada", "s1"));
    assert_eq!(ada.ask(&registry, "jwt").await.unwrap(), "ada");

    let bob = call.clone().header("x-token", &token("bob", "s1"));
    assert_eq!(bob.ask(&registry, "jwt").await.unwrap(), "bob");
    let forged = call.clone().header("x-token", &token("ada", "other"));
    assert_eq!(forged.ask(&registry, "jwt").await, Err("refused"));
    assert_eq!(call.ask(&registry, "jwt").await, Err("no credentials"));
}

/// The name of one provider can start with the name of another.
#[tokio::test]
async fn a_sign_in_with_one_provider_is_none_with_another() {
    let registry = registry_for(
        TTL,
        vec![
            jwt("jwt", "s1", "authorization"),
            jwt("jwt2", "s2", "authorization"),
        ],
    );
    let theirs = token("ada", "s2");

    let call = get("/").header("authorization", &format!("Bearer {theirs}"));
    assert_eq!(call.ask(&registry, "jwt2").await.unwrap(), "ada");
    assert_eq!(call.ask(&registry, "jwt").await, Err("refused"));

    let shifted = get("/").header("authorization", &format!("2Bearer {theirs}"));
    assert_eq!(shifted.ask(&registry, "jwt").await, Err("refused"));
}

/// Each tenant's own identity service answers for its host.
#[tokio::test]
async fn a_token_of_one_tenant_is_none_on_the_host_of_another() {
    let server = MockServer::start().await;
    for (tenant, active) in [("a", true), ("b", false)] {
        Mock::given(method("POST"))
            .and(path(format!("/{tenant}/introspect")))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"active": active, "sub": "ada"})),
            )
            .mount(&server)
            .await;
    }
    let provider = ConventionAuthProvider::new(
        "tenants",
        Convention {
            base_suffix: ".example.cloud".into(),
            roles: vec![LabelRole::Namespace],
            default_service: Some("api".into()),
            port: 80,
            script: None,
            backend: BackendStrategy::default(),
            route_rules: vec![],
        },
        format!("{}/{{namespace}}/introspect", server.uri()),
        config(json!({"endpoint": ""})),
    )
    .unwrap();
    let registry = registry_for(TTL, vec![Arc::new(provider)]);
    let on = |host: &str| {
        get("/")
            .header("host", host)
            .header("authorization", "Bearer t-ada")
    };

    let own = on("a.example.cloud");
    assert_eq!(own.ask(&registry, "tenants").await.unwrap(), "ada");
    let other = on("b.example.cloud");
    assert_eq!(other.ask(&registry, "tenants").await, Err("no credentials"));
    let outside = on("evil.test");
    assert_eq!(outside.ask(&registry, "tenants").await, Err("refused"));
}

/// The auth service is told the method, the URL and the forwarded headers, and
/// may answer by any of them.
#[tokio::test]
async fn forward_auth_is_asked_about_each_different_request() {
    let server = MockServer::start().await;
    Mock::given(header("x-original-uri", "/public"))
        .and(header("x-original-method", "GET"))
        .and(header("cookie", "org=1"))
        .respond_with(ResponseTemplate::new(200).insert_header("X-Auth-Subject", "ada"))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(403))
        .with_priority(10)
        .mount(&server)
        .await;
    let provider =
        ForwardAuthProvider::from_config("forward", &config(json!({"endpoint": server.uri()})))
            .unwrap();
    let registry = registry_for(TTL, vec![Arc::new(provider)]);
    let to = |uri: &str| {
        get(uri)
            .header("authorization", "Bearer t-ada")
            .header("cookie", "org=1")
    };

    assert_eq!(
        to("/public").ask(&registry, "forward").await.unwrap(),
        "ada"
    );

    let admin = to("/admin");
    assert_eq!(admin.ask(&registry, "forward").await, Err("refused"));
    let delete = to("/public").method(Method::DELETE);
    assert_eq!(delete.ask(&registry, "forward").await, Err("refused"));
    let other_org = to("/public").header("cookie", "org=2");
    assert_eq!(other_org.ask(&registry, "forward").await, Err("refused"));
}

async fn introspection(expected_calls: u64) -> (MockServer, Arc<dyn AuthProviderInstance>) {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(body_string_contains("token=t-ada"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"active": true, "sub": "ada"})),
        )
        .expect(expected_calls)
        .mount(&server)
        .await;
    let provider =
        IntrospectionProvider::from_config("tokens", &config(json!({"endpoint": server.uri()})))
            .unwrap();
    (server, Arc::new(provider))
}

/// What the cache is for: an identity service is not asked about every request.
#[tokio::test]
async fn a_token_is_looked_up_once_within_the_ttl() {
    let (server, provider) = introspection(1).await;
    let registry = registry_for(TTL, vec![provider]);

    for uri in ["/", "/other", "/other?page=2"] {
        let call = get(uri).header("authorization", "Bearer t-ada");
        assert_eq!(call.ask(&registry, "tokens").await.unwrap(), "ada");
    }
    server.verify().await;
}

#[tokio::test]
async fn a_token_is_looked_up_again_after_the_ttl() {
    let (server, provider) = introspection(2).await;
    let registry = registry_for(Duration::from_millis(50), vec![provider]);
    let call = get("/").header("authorization", "Bearer t-ada");

    assert_eq!(call.ask(&registry, "tokens").await.unwrap(), "ada");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(call.ask(&registry, "tokens").await.unwrap(), "ada");
    server.verify().await;
}

#[tokio::test]
async fn a_ttl_of_zero_turns_the_cache_off() {
    let (server, provider) = introspection(2).await;
    let registry = registry_for(Duration::ZERO, vec![provider]);
    let call = get("/").header("authorization", "Bearer t-ada");

    for _ in 0..2 {
        assert_eq!(call.ask(&registry, "tokens").await.unwrap(), "ada");
    }
    server.verify().await;
}

#[tokio::test]
async fn forward_auth_is_asked_once_about_the_same_request() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).insert_header("X-Auth-Subject", "ada"))
        .expect(1)
        .mount(&server)
        .await;
    let provider =
        ForwardAuthProvider::from_config("forward", &config(json!({"endpoint": server.uri()})))
            .unwrap();
    let registry = registry_for(TTL, vec![Arc::new(provider)]);
    let call = get("/public").header("authorization", "Bearer t-ada");

    for _ in 0..2 {
        assert_eq!(call.ask(&registry, "forward").await.unwrap(), "ada");
    }
    server.verify().await;
}
