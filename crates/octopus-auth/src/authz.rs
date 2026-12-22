//! Authorization engine combining role/scope checks, Rhai scripts, and OPA

use crate::authzen::{AuthZenClient, Authorizer};
use crate::opa::{AuthzContext, AuthzDecision, OpaClient};
use crate::registry::Principal;
use octopus_config::types::{AuthzAction, AuthzConfig, AuthzEngine, AuthzRule};
use rhai::packages::{Package, StandardPackage};
use std::collections::HashMap;
use std::sync::Arc;
use tracing::warn;

/// Route-level authorization context
#[derive(Debug, Clone)]
pub struct RouteAuthzContext {
    /// Required roles (any match)
    pub require_roles: Vec<String>,
    /// Required scopes (all must match)
    pub require_scopes: Vec<String>,
    /// Custom Rhai authz rule
    pub custom_rule: Option<String>,
}

/// Authorization evaluator
pub struct AuthzEvaluator {
    engine: AuthzEngine,
    global_rules: Vec<AuthzRule>,
    opa: Option<Arc<OpaClient>>,
    authzen: Option<Arc<AuthZenClient>>,
    /// Rhai's standard functions, shared by the engine each rule runs on.
    rhai_std: rhai::Shared<rhai::Module>,
}

impl std::fmt::Debug for AuthzEvaluator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthzEvaluator")
            .field("engine", &self.engine)
            .field("global_rules_count", &self.global_rules.len())
            .field("opa", &self.opa.is_some())
            .field("authzen", &self.authzen.is_some())
            .finish()
    }
}

impl AuthzEvaluator {
    /// Create from config
    pub fn from_config(config: &AuthzConfig) -> anyhow::Result<Self> {
        let opa = if let Some(ref opa_config) = config.opa {
            Some(Arc::new(OpaClient::from_config(opa_config)?))
        } else {
            None
        };

        let authzen = if let Some(ref az_config) = config.authzen {
            Some(Arc::new(AuthZenClient::from_config(az_config)?))
        } else {
            None
        };

        Ok(Self {
            engine: config.engine.clone(),
            global_rules: config.global_rules.clone(),
            opa,
            authzen,
            rhai_std: StandardPackage::new().as_shared_module(),
        })
    }

    /// Build the shared authorization context passed to external PDPs (OPA/AuthZEN).
    fn build_context(
        &self,
        principal: &Principal,
        request_method: &str,
        request_path: &str,
        request_headers: &HashMap<String, String>,
        route_upstream: &str,
        route_metadata: &HashMap<String, String>,
    ) -> AuthzContext {
        AuthzContext {
            principal: principal.into(),
            request: crate::opa::AuthzRequest {
                method: request_method.to_string(),
                path: request_path.to_string(),
                headers: request_headers.clone(),
            },
            route: crate::opa::AuthzRoute {
                upstream: route_upstream.to_string(),
                path: request_path.to_string(),
                metadata: route_metadata.clone(),
            },
        }
    }

    /// Evaluate authorization for a request
    pub async fn evaluate(
        &self,
        principal: &Principal,
        route_ctx: &RouteAuthzContext,
        request_method: &str,
        request_path: &str,
        request_headers: &HashMap<String, String>,
        route_upstream: &str,
        route_metadata: &HashMap<String, String>,
    ) -> anyhow::Result<AuthzDecision> {
        // 1. Check required roles (fast, no engine needed)
        if !route_ctx.require_roles.is_empty() {
            let has_any = route_ctx
                .require_roles
                .iter()
                .any(|r| principal.roles.contains(r));
            if !has_any {
                return Ok(AuthzDecision::Deny(format!(
                    "Required role(s): {:?}, principal has: {:?}",
                    route_ctx.require_roles, principal.roles
                )));
            }
        }

        // 2. Check required scopes (all must match)
        if !route_ctx.require_scopes.is_empty() {
            let has_all = route_ctx
                .require_scopes
                .iter()
                .all(|s| principal.scopes.contains(s));
            if !has_all {
                return Ok(AuthzDecision::Deny(format!(
                    "Required scope(s): {:?}, principal has: {:?}",
                    route_ctx.require_scopes, principal.scopes
                )));
            }
        }

        // 3. Evaluate custom route-level rule
        if let Some(ref rule) = route_ctx.custom_rule {
            match self.evaluate_rhai_rule(rule, principal, request_method, request_path) {
                Ok(true) => {}
                Ok(false) => {
                    return Ok(AuthzDecision::Deny(
                        "Authz rule evaluated to false".to_string(),
                    ))
                }
                Err(reason) => return Ok(AuthzDecision::Deny(reason)),
            }
        }

        // 3b. When AuthZEN is the primary engine it is authoritative for the
        // whole request: subject = principal, action = HTTP method, resource =
        // request path. (OpenID AuthZEN Authorization API 1.0.)
        if matches!(self.engine, AuthzEngine::AuthZen) {
            return if let Some(ref pdp) = self.authzen {
                let ctx = self.build_context(
                    principal,
                    request_method,
                    request_path,
                    request_headers,
                    route_upstream,
                    route_metadata,
                );
                pdp.evaluate(&ctx).await
            } else {
                warn!("authz engine is AuthZen but no PDP configured; denying");
                Ok(AuthzDecision::Deny(
                    "AuthZEN PDP not configured".to_string(),
                ))
            };
        }

        // 4. Evaluate global rules
        for rule in &self.global_rules {
            let context = || {
                self.build_context(
                    principal,
                    request_method,
                    request_path,
                    request_headers,
                    route_upstream,
                    route_metadata,
                )
            };
            // An external engine answers "allow" or "deny" itself; `action`
            // says how to read the result of a Rhai expression.
            let engine = rule.engine.as_ref().unwrap_or(&self.engine);
            let refused = match (engine, &self.opa, &self.authzen) {
                (AuthzEngine::Opa | AuthzEngine::Both, Some(opa), _) => {
                    opa.evaluate(&context()).await? != AuthzDecision::Allow
                }
                (AuthzEngine::AuthZen, _, Some(pdp)) => {
                    pdp.evaluate(&context()).await? != AuthzDecision::Allow
                }
                _ => {
                    match self.evaluate_rhai_rule(
                        &rule.rule,
                        principal,
                        request_method,
                        request_path,
                    ) {
                        Ok(result) => result == (rule.action == AuthzAction::Deny),
                        Err(_) => true,
                    }
                }
            };
            if refused {
                return Ok(AuthzDecision::Deny(match rule.action {
                    AuthzAction::Allow => format!("Not allowed by rule '{}'", rule.name),
                    AuthzAction::Deny => format!("Denied by global rule '{}'", rule.name),
                }));
            }
        }

        Ok(AuthzDecision::Allow)
    }

    /// Evaluate a Rhai rule to its boolean result. A rule that cannot be
    /// compiled, fails, exceeds a limit or gives anything but a boolean is an
    /// error, which callers must refuse whatever the rule was meant to do.
    fn evaluate_rhai_rule(
        &self,
        rule: &str,
        principal: &Principal,
        request_method: &str,
        request_path: &str,
    ) -> Result<bool, String> {
        let mut principal_map = rhai::Map::new();
        principal_map.insert("id".into(), principal.id.clone().into());
        principal_map.insert("name".into(), principal.name.clone().into());
        principal_map.insert("roles".into(), string_array(&principal.roles));
        principal_map.insert("scopes".into(), string_array(&principal.scopes));
        let attributes: rhai::Map = principal
            .attributes
            .iter()
            .map(|(k, v)| (k.into(), json_to_rhai(v)))
            .collect();
        principal_map.insert("attributes".into(), attributes.into());
        let principal_map = rhai::Dynamic::from(principal_map);
        let given_text = text_len(&principal_map);

        let mut request_map = rhai::Map::new();
        request_map.insert("method".into(), request_method.to_string().into());
        request_map.insert("path".into(), request_path.to_string().into());

        let mut scope = rhai::Scope::new();
        scope.push_dynamic("principal", principal_map);
        scope.push("request", request_map);

        self.rule_engine(principal, given_text)
            .eval_with_scope::<rhai::Dynamic>(&mut scope, rule)
            .map_err(|e| e.to_string())
            .and_then(|result| {
                result
                    .as_bool()
                    .map_err(|kind| format!("expected a boolean, got {kind}"))
            })
            .map_err(|e| {
                warn!(rule = %rule, error = %e, "Rhai authz rule evaluation error");
                format!("Authz rule error: {e}")
            })
    }

    /// An engine whose role and scope helpers answer for `principal`.
    ///
    /// The helpers are native functions: a function defined in the script would
    /// not see the variables around it, and would count towards the limits set
    /// for the rule. They hold the principal's roles and scopes, hence an engine
    /// per evaluation. That is cheap, since the standard functions are shared.
    ///
    /// Rhai counts all the text in a map each time a rule calls a method on it
    /// or on something in it. `given_text`, the text in `principal`, comes on
    /// top of the limit, or a token with long claims would make rules fail.
    fn rule_engine(&self, principal: &Principal, given_text: usize) -> rhai::Engine {
        let mut engine = rhai::Engine::new_raw();
        engine.register_global_module(self.rhai_std.clone());
        engine.set_max_expr_depths(25, 10);
        engine.set_max_operations(10_000);
        engine.set_max_string_size(4096 + given_text);
        engine.set_max_array_size(10_000);
        engine.set_max_map_size(10_000);
        // A misspelled field must not read as "no value", which would quietly
        // turn off a `deny` rule.
        engine.set_fail_on_invalid_map_property(true);

        let roles: Arc<[String]> = principal.roles.clone().into();
        let scopes: Arc<[String]> = principal.scopes.clone().into();

        let held = roles.clone();
        engine.register_fn("has_role", move |role: &str| holds(&held, role));
        engine.register_fn("has_scope", move |scope: &str| holds(&scopes, scope));
        let held = roles.clone();
        engine.register_fn("has_any_role", move |wanted: rhai::Array| {
            wanted.iter().any(|role| holds_dynamic(&held, role))
        });
        engine.register_fn("has_all_roles", move |wanted: rhai::Array| {
            wanted.iter().all(|role| holds_dynamic(&roles, role))
        });
        engine
    }
}

fn holds(held: &[String], wanted: &str) -> bool {
    held.iter().any(|h| h == wanted)
}

/// An element that is not a string is a role nobody holds.
fn holds_dynamic(held: &[String], wanted: &rhai::Dynamic) -> bool {
    wanted
        .as_immutable_string_ref()
        .is_ok_and(|wanted| holds(held, &wanted))
}

fn string_array(values: &[String]) -> rhai::Dynamic {
    values
        .iter()
        .map(|v| rhai::Dynamic::from(v.clone()))
        .collect::<rhai::Array>()
        .into()
}

/// Bytes of text in a value, including the values inside it, as Rhai counts
/// them for its limit on strings.
fn text_len(value: &rhai::Dynamic) -> usize {
    if let Ok(text) = value.as_immutable_string_ref() {
        text.len()
    } else if let Ok(items) = value.as_array_ref() {
        items.iter().map(text_len).sum()
    } else if let Ok(fields) = value.as_map_ref() {
        fields.values().map(text_len).sum()
    } else {
        0
    }
}

/// A claim as the Rhai value of the same type (`null` is `()`).
fn json_to_rhai(value: &serde_json::Value) -> rhai::Dynamic {
    use serde_json::Value;
    match value {
        Value::Null => rhai::Dynamic::UNIT,
        Value::Bool(b) => (*b).into(),
        Value::Number(n) => match (n.as_i64(), n.as_f64()) {
            (Some(i), _) => i.into(),
            (None, Some(f)) => f.into(),
            (None, None) => rhai::Dynamic::UNIT,
        },
        Value::String(s) => s.clone().into(),
        Value::Array(items) => items
            .iter()
            .map(json_to_rhai)
            .collect::<rhai::Array>()
            .into(),
        Value::Object(fields) => fields
            .iter()
            .map(|(k, v)| (k.into(), json_to_rhai(v)))
            .collect::<rhai::Map>()
            .into(),
    }
}
