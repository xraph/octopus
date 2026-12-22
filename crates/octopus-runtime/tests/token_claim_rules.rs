//! Authorization by the claims of a JWT, through a running gateway: Rhai rules
//! read them, and an external policy server receives them.

mod support;

use bytes::Bytes;
use http_body_util::Full;
use jsonwebtoken::{encode, EncodingKey, Header};
use serde_json::{json, Value};
use support::{spawn_upstream, Gateway};
use wiremock::matchers::body_partial_json;
use wiremock::{Mock, MockServer, ResponseTemplate};

const SECRET: &str = "a-secret-for-tests";

const PROVIDERS: &str = r"auth_providers:
  tokens: {type: jwt, secret: a-secret-for-tests}
";

/// A token for user `u-1` with these claims.
fn token(extra: Value) -> String {
    let exp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 600;
    let mut claims = json!({"sub": "u-1", "exp": exp});
    claims
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    let key = EncodingKey::from_secret(SECRET.as_bytes());
    encode(&Header::default(), &claims, &key).unwrap()
}

async fn get(gw: &Gateway, path: &str, token: &str) -> u16 {
    let req = http::Request::builder()
        .uri(format!("http://{}{path}", gw.addr))
        .header("authorization", format!("Bearer {token}"))
        .body(Full::new(Bytes::new()))
        .unwrap();
    support::send(req).await.0
}

/// The global rule is the one in the example configs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rhai_rules_decide_by_the_claims_of_a_jwt() {
    let upstream = spawn_upstream().await;
    let config = format!(
        r#"  - {{path: /any, methods: [GET], upstream: up}}
  - {{path: /level, methods: [GET], upstream: up, authz_rule: 'principal.attributes.level >= 3'}}
{PROVIDERS}auth:
  default_provider: tokens
  authz:
    global_rules:
      - name: block-suspended
        rule: 'principal.attributes.get("suspended") == true'
        action: deny
"#
    );
    let gw = Gateway::start(upstream.addr(), "", &config).await;

    let mut statuses = Vec::new();
    for (path, claims) in [
        ("/any", json!({"suspended": true})),
        ("/any", json!({"suspended": false})),
        ("/any", json!({})),
        ("/level", json!({"level": 3})),
        ("/level", json!({"level": 2})),
        ("/level", json!({})),
        ("/level", json!({"level": 3, "suspended": true})),
    ] {
        let token = token(claims.clone());
        // Twice: the second time the principal comes from the token cache.
        let answers = [get(&gw, path, &token).await, get(&gw, path, &token).await];
        statuses.push((path, claims.to_string(), answers));
    }
    let expected = [
        ("/any", r#"{"suspended":true}"#, [403, 403]),
        ("/any", r#"{"suspended":false}"#, [200, 200]),
        ("/any", "{}", [200, 200]),
        ("/level", r#"{"level":3}"#, [200, 200]),
        ("/level", r#"{"level":2}"#, [403, 403]),
        ("/level", "{}", [403, 403]),
        ("/level", r#"{"level":3,"suspended":true}"#, [403, 403]),
    ]
    .map(|(path, claims, answers)| (path, claims.to_string(), answers));
    assert_eq!(statuses, expected);
    assert_eq!(upstream.hits(), 6, "only the allowed requests go upstream");
    gw.stop().await;
}

/// The policy server sees the claims with their JSON type, and a decision for
/// one token is not reused for another token of the same user.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn policy_servers_receive_the_claims_of_a_jwt() {
    for (engine, block, matching) in [
        (
            "opa",
            "opa",
            json!({"input": {"principal": {"id": "u-1", "attributes": {"level": 3}}}}),
        ),
        (
            "auth_zen",
            "authzen",
            json!({"subject": {"id": "u-1", "properties": {"level": 3}}}),
        ),
    ] {
        let policy = MockServer::start().await;
        Mock::given(body_partial_json(matching))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"result": true, "decision": true})),
            )
            .mount(&policy)
            .await;
        Mock::given(wiremock::matchers::any())
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"result": false, "decision": false})),
            )
            .with_priority(10)
            .mount(&policy)
            .await;

        let upstream = spawn_upstream().await;
        let config = format!(
            r#"  - {{path: /any, methods: [GET], upstream: up}}
{PROVIDERS}auth:
  default_provider: tokens
  authz:
    engine: {engine}
    {block}: {{endpoint: "{}", timeout: 5s}}
    global_rules:
      - {{name: policy, rule: policy}}
"#,
            policy.uri()
        );
        let gw = Gateway::start(upstream.addr(), "", &config).await;
        assert_eq!(
            [
                get(&gw, "/any", &token(json!({"level": 3}))).await,
                get(&gw, "/any", &token(json!({"level": 2}))).await,
                get(&gw, "/any", &token(json!({"level": "3"}))).await,
            ],
            [200, 403, 403],
            "{engine}"
        );
        gw.stop().await;
    }
}
