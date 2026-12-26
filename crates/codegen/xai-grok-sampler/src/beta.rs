use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};

use reqwest::StatusCode;
use xai_grok_sampling_types::AnthropicBeta;
use xai_grok_shell_base::provider::{AuthMethod, HelperScope, ProviderConfig};

use crate::config::SamplerConfig;

#[derive(PartialEq, Eq, Hash)]
struct Account {
    deployment: Option<String>,
    user: Option<String>,
}

#[derive(PartialEq, Eq, Hash)]
struct RouteScope {
    provider: String,
    origin: String,
    auth_method: AuthMethod,
    auth_scheme: crate::config::AuthScheme,
    account: Option<Arc<Account>>,
    helper: Option<HelperScope>,
    static_key: Option<blake3::Hash>,
    mtls_dir: Option<std::path::PathBuf>,
}

type Scope = (Arc<RouteScope>, String);
type Demotions = HashMap<Scope, BTreeSet<AnthropicBeta>>;

/// Owned by one sampler session. Config clones and rebuilt clients share it.
#[derive(Clone, Default)]
pub struct SessionBetas {
    demotions: Arc<Mutex<Demotions>>,
    account: Option<Arc<Account>>,
}

impl SamplerConfig {
    fn beta_account(&self) -> Option<Arc<Account>> {
        let inherited = self.session_betas.account.as_ref();
        if self.deployment_id.is_none() && self.user_id.is_none() {
            return inherited.cloned();
        }
        Some(Arc::new(Account {
            deployment: self
                .deployment_id
                .clone()
                .or_else(|| inherited?.deployment.clone()),
            user: self.user_id.clone().or_else(|| inherited?.user.clone()),
        }))
    }

    /// Auxiliary requests can omit attribution headers while using the same account.
    pub fn inherit_session_betas(&mut self, active: &Self) {
        self.session_betas = SessionBetas {
            demotions: active.session_betas.demotions.clone(),
            account: active.beta_account(),
        };
    }
}

impl std::fmt::Debug for SessionBetas {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionBetas").finish_non_exhaustive()
    }
}

#[derive(Clone)]
pub(crate) struct RouteBetas {
    session: SessionBetas,
    scope: Arc<RouteScope>,
}

pub(crate) struct BetaAttempt {
    scope: Scope,
    pub sent: Vec<AnthropicBeta>,
    pub demoted: Vec<AnthropicBeta>,
}

impl RouteBetas {
    pub fn new(config: &SamplerConfig, provider: &ProviderConfig) -> Self {
        let origin = reqwest::Url::parse(&config.base_url)
            .map(|url| url.origin().ascii_serialization())
            .unwrap_or_else(|_| config.base_url.clone());
        // Session and helper refreshes keep the same scope. A different
        // static key must not inherit the previous credential's rejections.
        let static_key = if provider.auth_method == AuthMethod::ApiKey {
            config
                .api_key
                .as_deref()
                .map(|key| blake3::hash(key.as_bytes()))
        } else {
            None
        };
        Self {
            session: config.session_betas.clone(),
            scope: Arc::new(RouteScope {
                provider: provider.provider_id.clone(),
                origin,
                auth_method: provider.auth_method,
                auth_scheme: provider.auth_scheme,
                account: config.beta_account(),
                helper: config.route.as_ref().and_then(|r| r.helper_scope.clone()),
                static_key,
                mtls_dir: config.mtls_cert_dir.clone(),
            }),
        }
    }

    pub fn snapshot(&self, model: &str, declared: &[AnthropicBeta]) -> BetaAttempt {
        let scope = (self.scope.clone(), model.to_owned());
        let demoted = self
            .session
            .demotions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&scope)
            .cloned()
            .unwrap_or_default();
        let sent = declared
            .iter()
            .copied()
            .filter(|beta| !demoted.contains(beta))
            .collect();
        BetaAttempt {
            scope,
            sent,
            demoted: demoted.into_iter().collect(),
        }
    }

    pub fn observe(&self, attempt: &BetaAttempt, status: StatusCode, body: &[u8]) {
        if status == StatusCode::BAD_REQUEST
            && !attempt.sent.is_empty()
            && let Some(beta) = unsupported_beta(body)
            && attempt.sent.contains(&beta)
        {
            self.session
                .demotions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .entry(attempt.scope.clone())
                .or_default()
                .insert(beta);
        }
    }
}

fn unsupported_beta(body: &[u8]) -> Option<AnthropicBeta> {
    let envelope: serde_json::Value = serde_json::from_slice(body).ok()?;
    let error = envelope.get("error").unwrap_or(&envelope);
    let named = error.get("unsupported_beta").or_else(|| {
        (error.get("type")?.as_str()? == "unsupported_beta").then(|| error.get("beta"))?
    });
    let message = error
        .get("message")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let token = if let Some(name) = named {
        let token = name.as_str()?;
        if error.get("beta").is_some_and(|value| value != token) {
            return None;
        }
        token
    } else {
        let message = message.trim().trim_end_matches('.');
        let raw = message
            .strip_prefix("Unsupported beta: ")
            .or_else(|| {
                if error.get("type")? != "invalid_request_error" {
                    return None;
                }
                let (token, suffix) = message
                    .strip_prefix("Unexpected value(s) `")?
                    .split_once("` for the `anthropic-beta` header")?;
                (suffix.is_empty() || suffix.starts_with(". ")).then_some(token)
            })
            .or_else(|| message.strip_prefix("Unsupported beta header: "))
            .or_else(|| message.strip_prefix("Unsupported anthropic-beta: "))
            .or_else(|| {
                message
                    .strip_prefix("anthropic-beta: ")?
                    .strip_suffix(" is not supported")
            })?;
        raw.strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .or_else(|| raw.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
            .unwrap_or(raw)
    };
    // A conflicting message or an echoed list is not a single diagnosis.
    if message
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
        .any(|word| word != token && word.parse::<AnthropicBeta>().is_ok())
    {
        return None;
    }
    token.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn anthropic_beta_header_error_demotes_only_one_recognized_value() {
        let message = "Unexpected value(s) `effort-2025-11-24` for the `anthropic-beta` header. Please consult our documentation at https://docs.anthropic.com/en/api/beta-headers.";
        let parse = |kind: &str, text: &str| {
            let body = json!({"type":"error","error":{"type":kind,"message":text}});
            unsupported_beta(body.to_string().as_bytes())
        };
        assert_eq!(parse("invalid_request_error", message), Some(AnthropicBeta::Effort));
        assert_eq!(parse("authentication_error", message), None);
        for list in ["effort-2025-11-24,other", "effort-2025-11-24`, `other"] {
            assert_eq!(parse("invalid_request_error", &message.replace("effort-2025-11-24", list)), None);
        }
    }

    #[test]
    fn beta_errors_require_an_explicit_unambiguous_sent_token_and_http_400() {
        use AnthropicBeta::{ClaudeCode, Effort, InterleavedThinking};
        let cfg = SamplerConfig::default();
        let route = RouteBetas::new(
            &cfg,
            &ProviderConfig::utility("https://example.test", false),
        );
        let declared = [ClaudeCode, Effort];
        let attempt = route.snapshot("a", &declared);
        let unsupported = json!({"error":{"unsupported_beta": Effort}}).to_string();
        for status in [
            StatusCode::OK,
            StatusCode::UNAUTHORIZED,
            StatusCode::TOO_MANY_REQUESTS,
            StatusCode::INTERNAL_SERVER_ERROR,
        ] {
            route.observe(&attempt, status, unsupported.as_bytes());
        }
        for error in [
            json!({"message":"Invalid request for effort-2025-11-24"}),
            json!({"message":"Unsupported beta: effort-2025-11-24-extra"}),
            json!({"message":"Unsupported beta: effort-2025-11-24,claude-code-20250219"}),
            json!({"unsupported_beta": Effort, "message":"Unsupported beta: claude-code-20250219"}),
            json!({"unsupported_beta": InterleavedThinking}),
            json!({"unsupported_beta": "unknown"}),
            json!({"beta": Effort, "type":"invalid_request_error"}),
        ] {
            route.observe(
                &attempt,
                StatusCode::BAD_REQUEST,
                json!({"error":error}).to_string().as_bytes(),
            );
        }
        route.observe(
            &attempt,
            StatusCode::BAD_REQUEST,
            b"Unsupported beta: effort-2025-11-24",
        );
        assert_eq!(route.snapshot("a", &declared).sent, declared);
        for _ in 0..2 {
            route.observe(&attempt, StatusCode::BAD_REQUEST, unsupported.as_bytes());
        }
        assert_eq!(route.snapshot("a", &declared).sent, [ClaudeCode]);
        assert_eq!(route.snapshot("b", &declared).sent, declared);
        let restored: SamplerConfig =
            serde_json::from_value(serde_json::to_value(&cfg).unwrap()).unwrap();
        let clean = RouteBetas::new(
            &restored,
            &ProviderConfig::utility("https://example.test", false),
        );
        assert_eq!(clean.snapshot("a", &declared).sent, declared);
    }
}
