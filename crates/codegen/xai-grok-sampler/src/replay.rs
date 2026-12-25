//! Translate authenticated route facts and provider diagnostics at the HTTP boundary.
use crate::{SamplerConfig, beta::RouteBetas};
use serde_json::Value;
use xai_grok_sampling_types::{
    ApiBackend, ApiErrorCode, CanonicalBlock, ConversationItem, ConversationRequest,
    HistoryProjector, NativeKind, ReasoningEffort, ReplayAffinity, ReplayPlan, ReplayWire,
    RetryContext, SamplingError, WireCapabilities, replay_affinity,
};
use xai_grok_shell_base::provider::ProviderConfig;

pub(crate) fn affinity(
    betas: &RouteBetas,
    provider: &ProviderConfig,
    wire: &WireCapabilities,
    backend: &ApiBackend,
    model: &str,
    pin: Option<&str>,
    effort: Option<ReasoningEffort>,
) -> ReplayAffinity {
    let thinking_enabled = match backend {
        ApiBackend::Messages => xai_grok_sampling_types::request_validation::thinking_active(
            xai_grok_sampling_types::messages_thinking_config(model, effort).as_ref(),
        ),
        _ => wire.thinking && effort != Some(ReasoningEffort::None),
    };
    let sent = betas.snapshot(model, &wire.anthropic_betas).sent;
    ReplayAffinity {
        provider_id: provider.provider_id.clone(),
        wire: backend.into(),
        endpoint_origin: betas.origin().to_owned(),
        wire_model_id: model.to_owned(),
        account_scope: betas.account_scope(),
        enc_affinity_pin: pin
            .filter(|p| !p.is_empty())
            .map_or_else(|| "unpinned".into(), |p| format!("pin:{p}")),
        responses_framing: format!("{:?}", wire.responses_framing),
        thinking_enabled,
        replay_affecting_betas: sent.into_iter().map(|b| b.as_str().to_owned()).collect(),
    }
}

impl SamplerConfig {
    pub fn replay_affinity(&self, request: &ConversationRequest) -> ReplayAffinity {
        use xai_grok_shell_base::provider::{AuthMethod, ProviderSelection};
        let fallback;
        let (provider, wire) = if let Some(route) = &self.route {
            (&route.provider, &route.wire_capabilities)
        } else {
            fallback = (
                ProviderConfig::resolve(
                    &ProviderSelection::default(),
                    &self.base_url,
                    self.model_family,
                    if self.uses_session_token
                        || self
                            .bearer_resolver
                            .as_ref()
                            .is_some_and(|r| r.is_session_token())
                    {
                        AuthMethod::SessionToken
                    } else {
                        AuthMethod::ApiKey
                    },
                    self.auth_scheme,
                ),
                WireCapabilities::default(),
            );
            (&fallback.0, &fallback.1)
        };
        affinity(
            &RouteBetas::new(self, provider),
            provider,
            wire,
            &self.api_backend,
            request
                .model
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or(&self.model),
            self.extra_headers
                .get(xai_grok_sampling_types::ENC_AFFINITY_PIN_HEADER)
                .map(String::as_str),
            request.reasoning_effort.or(self.reasoning_effort),
        )
    }
}

/// Never classify free-form provider prose or a bare authentication failure.
pub(crate) fn rejection(status: u16, body: &[u8]) -> Option<SamplingError> {
    if !matches!(status, 400 | 401) {
        return None;
    }
    let value: Value = serde_json::from_slice(body).ok()?;
    let error = value.get("error").unwrap_or(&value);
    let code = error
        .get("code")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let coordinate = if code.is_empty() {
        order_diagnostic(error)
    } else {
        None
    };
    let param = error
        .get("param")
        .and_then(Value::as_str)
        .or(coordinate.as_deref());
    let encrypted = matches!(code, "invalid_encrypted_content" | "encrypted_content")
        || param.is_some_and(|p| p == "encrypted_content" || p.ends_with(".encrypted_content"));
    let signature = matches!(
        code,
        "invalid_signature" | "invalid_thought_signature" | "invalid_thinking_signature"
    ) || param
        .is_some_and(|p| p.ends_with(".signature") || p.ends_with(".thoughtSignature"));
    if !(encrypted || (status == 400 && signature)) {
        return None;
    }
    Some(SamplingError::Api {
        status: reqwest::StatusCode::from_u16(status).ok()?,
        message: "Provider rejected a replayed reasoning block".into(),
        model_metadata: None,
        retry_after_secs: None,
        should_retry: None,
        error_code: Some(ApiErrorCode::ReplayRejected {
            block_hash: None,
            code: if encrypted {
                "invalid_encrypted_content"
            } else {
                "invalid_signature"
            }
            .into(),
            item_id: error
                .get("item_id")
                .and_then(Value::as_str)
                .map(str::to_owned),
            param: param.map(str::to_owned),
        }),
    })
}

fn indexed<'a>(param: &'a str, collection: &str) -> Option<(usize, &'a str)> {
    let (index, rest) = param
        .strip_prefix(collection)?
        .strip_prefix('[')?
        .split_once(']')?;
    Some((index.parse().ok()?, rest))
}

/// The Messages API returns this diagnostic with dotted coordinates and
/// no structured param. Accept only the exact, typed response shape.
fn order_diagnostic(error: &Value) -> Option<String> {
    if error.get("type")? != "invalid_request_error" {
        return None;
    }
    let path = error.get("message")?.as_str()?
        .strip_suffix(": `thinking` or `redacted_thinking` blocks in the latest assistant message cannot be modified. These blocks must remain as they were in the original response.")?;
    let (message, block) = path.strip_prefix("messages.")?.split_once(".content.")?;
    Some(format!(
        "messages[{}].content[{}].signature",
        message.parse::<usize>().ok()?,
        block.parse::<usize>().ok()?
    ))
}

/// Capture only the rejected opaque block, after every input insertion,
/// replacement and removal. An invalid coordinate cannot select a neighbor.
pub(crate) fn with_responses_coordinate(mut error: SamplingError, body: &Value) -> SamplingError {
    if let SamplingError::Api {
        error_code:
            Some(ApiErrorCode::ReplayRejected {
                param: Some(param),
                block_hash,
                ..
            }),
        ..
    } = &mut error
        && let Some((position, ".encrypted_content")) = indexed(param, "input")
    {
        *block_hash = body
            .get("input")
            .and_then(|input| input.get(position))
            .and_then(|item| item.get("encrypted_content"))
            .and_then(Value::as_str)
            .filter(|payload| !payload.is_empty())
            .map(|payload| blake3::hash(payload.as_bytes()).to_hex().to_string());
    }
    error
}

pub(crate) fn with_messages_coordinate(mut error: SamplingError, bytes: &[u8]) -> SamplingError {
    if let SamplingError::Api {
        error_code:
            Some(ApiErrorCode::ReplayRejected {
                param: Some(param),
                block_hash,
                ..
            }),
        ..
    } = &mut error
    {
        *block_hash = emitted_signature_hash(bytes, param);
    }
    error
}

fn emitted_signature_hash(bytes: &[u8], param: &str) -> Option<String> {
    let (message, rest) = indexed(param, "messages")?;
    let (block, field) = indexed(rest, ".content")?;
    if field != ".signature" {
        return None;
    }
    let body: Value = serde_json::from_slice(bytes).ok()?;
    let signature = body
        .get("messages")?
        .get(message)?
        .get("content")?
        .get(block)?
        .get("signature")?
        .as_str()?;
    Some(blake3::hash(signature.as_bytes()).to_hex().to_string())
}

/// Stage only one visible sidecar, in the attempt's private request. The returned
/// capability cannot publish anything until its matching stream completes.
pub(crate) fn begin<'a>(
    request: &mut ConversationRequest,
    error: &SamplingError,
    binding: &'a ReplayAffinity,
    attempt_id: u64,
    head: u64,
) -> Option<replay_affinity::PendingRetry<'a>> {
    let SamplingError::Api {
        status,
        error_code:
            Some(ApiErrorCode::ReplayRejected {
                block_hash,
                code,
                item_id,
                param,
            }),
        ..
    } = error
    else {
        return None;
    };
    let plan = ReplayPlan::capture(&request.items);
    let visible = replay_affinity::project(&plan.blocks, binding, &plan.rewrites, &plan.overlay);
    let rejected_hash = match param.as_deref() {
        Some("encrypted_content" | "signature" | "thoughtSignature") | None => None,
        Some(p) if binding.wire == ReplayWire::Responses => {
            let (_, ".encrypted_content") = indexed(p, "input")? else {
                return None;
            };
            Some(block_hash.clone()?)
        }
        Some(p) if binding.wire == ReplayWire::Messages => Some(
            block_hash
                .clone()
                .or_else(|| emitted_signature_hash(request.encoded.as_ref()?.as_bytes(), p))?,
        ),
        _ => return None,
    };
    let mut matches = request
        .items
        .iter()
        .zip(&visible)
        .zip(&plan.blocks)
        .filter_map(|((item, view), block)| {
            let CanonicalBlock::Native { kind, .. } = block else {
                return None;
            };
            let source_id = match item {
                ConversationItem::Reasoning(r) => r.id.as_deref(),
                _ => {
                    let raw = HistoryProjector::compaction_native(item)?;
                    raw.raw.get("id").and_then(Value::as_str)
                }
            };
            if (*kind == NativeKind::EncryptedContent) != (code == "invalid_encrypted_content")
                || item_id.as_deref().is_some_and(|id| source_id != Some(id))
                || rejected_hash
                    .as_deref()
                    .is_some_and(|hash| view.native.as_deref() != Some(hash))
            {
                return None;
            }
            view.native.as_deref()
        });
    let hash = matches.next()?;
    if matches.next().is_some()
        || visible
            .iter()
            .filter(|v| v.native.as_deref() == Some(hash))
            .count()
            != 1
    {
        return None;
    }
    let retry = replay_affinity::begin_retry(
        &plan.blocks,
        RetryContext {
            attempt_id,
            head,
            binding,
        },
        &plan.rewrites,
        &plan.overlay,
        hash,
        status.as_u16(),
    )?;
    for (item, (old, projected)) in request
        .items
        .iter_mut()
        .zip(visible.iter().zip(&retry.projected))
    {
        if old.native != projected.native {
            if let ConversationItem::Reasoning(r) = item {
                r.item.encrypted_content = None;
                r.item.id = None;
            } else if !HistoryProjector::suppress_compaction(item) {
                return None;
            }
        }
    }
    request.invalidate_encoded();
    Some(retry)
}

#[cfg(test)]
mod compact_recovery {
    use super::*;
    use xai_grok_sampling_types::{
        BackendToolCallItem, BackendToolKind, CodexRawInputItem, ReplayOverlay, RetryTerminal,
    };

    #[test]
    fn messages_order_coordinates_resolve_against_the_emitted_block_only() {
        let body = include_bytes!(
            "../../xai-grok-sampling-types/testdata/order_400/bk_bucketed_opus55_body.json"
        );
        let error = rejection(400, body).unwrap();
        let encoded =
            br#"{"messages":[{},{"content":[{"signature":"retain"},{"signature":"reject"}]}]}"#;
        let error = with_messages_coordinate(error, encoded);
        let SamplingError::Api {
            error_code: Some(ApiErrorCode::ReplayRejected { block_hash, .. }),
            ..
        } = error
        else {
            panic!("missing rejection evidence");
        };
        assert_eq!(
            block_hash.unwrap(),
            blake3::hash(b"reject").to_hex().to_string()
        );
    }

    fn checkpoint(binding: &ReplayAffinity, id: &str) -> ConversationItem {
        let native = ConversationItem::BackendToolCall(BackendToolCallItem {
            kind: BackendToolKind::CodexRawInput(CodexRawInputItem {
                id: id.into(),
                source_affinity: Some(Box::new(binding.clone())),
                raw: serde_json::json!({"id": id, "type": "compaction", "encrypted_content": format!("opaque-{id}")}),
                cross_provider_fallback: None,
                mint_tag: None,
            }),
        });
        let mut rows = vec![native];
        HistoryProjector::seal_remote_compaction(
            &mut rows,
            &[ConversationItem::user("source")],
            100,
            format!("prior context\nsummary {id}"),
        )
        .unwrap();
        rows.pop().unwrap()
    }

    #[test]
    fn encrypted_compaction_retry_restores_one_readable_row_and_commits_only_on_success() {
        let route = ReplayAffinity {
            provider_id: "test".into(),
            wire: ReplayWire::Responses,
            endpoint_origin: "origin".into(),
            wire_model_id: "model".into(),
            account_scope: "scope".into(),
            enc_affinity_pin: "pin".into(),
            responses_framing: "responses".into(),
            thinking_enabled: false,
            replay_affecting_betas: Default::default(),
        };
        let canonical = ConversationRequest::from_items(vec![
            checkpoint(&route, "one"),
            checkpoint(&route, "two"),
            ConversationItem::user("tail"),
        ]);
        let error = rejection(
            401,
            br#"{"error":{"code":"invalid_encrypted_content","item_id":"two"}}"#,
        )
        .unwrap();
        let ambiguous =
            rejection(400, br#"{"error":{"code":"invalid_encrypted_content"}}"#).unwrap();
        assert!(begin(&mut canonical.clone(), &ambiguous, &route, 2, 3).is_none());

        for projected_first in [false, true] {
            let mut request = canonical.clone();
            if projected_first {
                HistoryProjector::project(&mut request, &route, &Default::default());
            }
            let pending = begin(&mut request, &error, &route, 2, 3).unwrap();
            HistoryProjector::project(&mut request, &route, &Default::default());
            let [first, second, tail] = request.items.as_slice() else {
                panic!("unexpected row count")
            };
            assert!(matches!(first, ConversationItem::BackendToolCall(_)));
            assert_eq!(second.text_content(), "prior context\nsummary two");
            assert_eq!(tail.text_content(), "tail");
            let context = RetryContext {
                attempt_id: 2,
                head: 3,
                binding: &route,
            };
            let mut overlay = ReplayOverlay::default();
            let terminal = if projected_first {
                RetryTerminal::Completed
            } else {
                RetryTerminal::UnexpectedEof
            };
            let result = pending.finish(context, 200, terminal, &mut overlay);
            assert_eq!(result.accepted, projected_first);

            let mut next = canonical.clone();
            let mut accepted = vec![ConversationItem::assistant("accepted")];
            HistoryProjector::stamp(&mut accepted, &route, 0, &overlay);
            next.items.extend(accepted);
            HistoryProjector::project(&mut next, &route, &Default::default());
            let [first, second, ..] = next.items.as_slice() else {
                panic!("missing checkpoint")
            };
            assert!(matches!(first, ConversationItem::BackendToolCall(_)));
            assert_eq!(
                matches!(second, ConversationItem::Assistant(_)),
                projected_first
            );
        }
    }
}
