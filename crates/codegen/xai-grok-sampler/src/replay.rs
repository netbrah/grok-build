//! Translate authenticated route facts and provider diagnostics at the HTTP boundary.
use crate::{
    SamplerConfig,
    beta::{BetaAttempt, RouteBetas},
};
use serde_json::Value;
use xai_grok_sampling_types::{
    ApiBackend, ApiErrorCode, CanonicalBlock, ConversationItem, ConversationRequest,
    HistoryProjector, NativeKind, ReasoningEffort, ReplayAffinity, ReplayPlan, ReplayWire,
    RetryContext, SamplingError, WireCapabilities, replay_affinity,
};
use xai_grok_shell_base::provider::ProviderConfig;

pub(crate) fn effective_betas(
    betas: &RouteBetas,
    provider: &ProviderConfig,
    wire: &WireCapabilities,
    model: &str,
) -> BetaAttempt {
    use xai_grok_sampling_types::{AnthropicBeta::MidConversationToolChanges, ToolSearchMode};
    let mut attempt = betas.snapshot(model, &wire.anthropic_betas);
    if (wire.tool_search != ToolSearchMode::Client
        || provider.auth_method == xai_grok_shell_base::provider::AuthMethod::Anonymous)
        && attempt.sent.contains(&MidConversationToolChanges)
    {
        attempt.sent.retain(|b| *b != MidConversationToolChanges);
        attempt.demoted.push(MidConversationToolChanges);
    }
    attempt
}

pub(crate) fn affinity(
    betas: &RouteBetas,
    provider: &ProviderConfig,
    wire: &WireCapabilities,
    backend: &ApiBackend,
    model: &str,
    pin: Option<&str>,
    effort: Option<ReasoningEffort>,
) -> (ReplayAffinity, BetaAttempt) {
    let thinking_enabled = match backend {
        ApiBackend::Messages => xai_grok_sampling_types::request_validation::thinking_active(
            xai_grok_sampling_types::messages_thinking_config(model, effort).as_ref(),
        ),
        _ => wire.thinking && effort != Some(ReasoningEffort::None),
    };
    let attempt = effective_betas(betas, provider, wire, model);
    let binding = ReplayAffinity {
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
        replay_affecting_betas: attempt.sent.iter().map(|b| b.as_str().to_owned()).collect(),
    };
    (binding, attempt)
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
                    } else if self.bearer_resolver.is_some() {
                        AuthMethod::ExecCommand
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
        .0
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

/// Resolve coordinates after wire-specific reordering, orphan removal and
/// native part expansion. Never fall back to a neighbor for an invalid path.
pub(crate) fn with_gemini_coordinate(mut error: SamplingError, bytes: &[u8]) -> SamplingError {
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
        *block_hash = gemini_signature_hash(bytes, param);
    }
    error
}

fn gemini_signature_hash(bytes: &[u8], param: &str) -> Option<String> {
    let body: Value = serde_json::from_slice(bytes).ok()?;
    let signature = if let Some((message, rest)) = indexed(param, "contents") {
        let (part, ".thoughtSignature") = indexed(rest, ".parts")? else {
            return None;
        };
        body.get("contents")?
            .get(message)?
            .get("parts")?
            .get(part)?
            .get("thoughtSignature")?
    } else {
        let (step, ".signature") = indexed(param, "input")? else {
            return None;
        };
        body.get("input")?.get(step)?.get("signature")?
    };
    let payload = signature.as_str().filter(|s| {
        !s.is_empty() && *s != xai_grok_sampling_types::SKIP_THOUGHT_SIGNATURE_VALIDATOR
    })?;
    Some(blake3::hash(payload.as_bytes()).to_hex().to_string())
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
    let google = matches!(
        binding.wire,
        ReplayWire::GenerateContent | ReplayWire::Interactions
    );
    let mut plan = ReplayPlan::capture(&request.items);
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
        Some(_) if google => Some(block_hash.clone()?),
        _ => return None,
    };
    if google && code == "invalid_signature" && item_id.is_none() {
        // A server tool part can carry a signature with no reasoning sibling.
        // Append these after the canonical slots so row indices stay stable.
        for slot in HistoryProjector::gemini_native_signatures(&mut request.items, binding) {
            let payload = slot.as_deref()?;
            plan.blocks.push(CanonicalBlock::Native {
                text: String::new(),
                block_hash: blake3::hash(payload.as_bytes()).to_hex().to_string(),
                binding: Box::new(binding.clone()),
                kind: NativeKind::GeminiThought,
            });
        }
    }
    let visible = replay_affinity::project(&plan.blocks, binding, &plan.rewrites, &plan.overlay);
    let mut matches =
        visible
            .iter()
            .zip(&plan.blocks)
            .enumerate()
            .filter_map(|(index, (view, block))| {
                let CanonicalBlock::Native { kind, .. } = block else {
                    return None;
                };
                let source_id = match request.items.get(index) {
                    Some(ConversationItem::Reasoning(r)) => r.id.as_deref(),
                    Some(item) => {
                        let raw = HistoryProjector::compaction_native(item)?;
                        raw.raw.get("id").and_then(Value::as_str)
                    }
                    None => None,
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
    // Gemini mirrors one opaque signature in reasoning and native parts.
    // Distinct candidates remain ambiguous without a coordinate.
    if matches.any(|other| !google || other != hash)
        || (!google
            && visible
                .iter()
                .filter(|v| v.native.as_deref() == Some(hash))
                .count()
                != 1)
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
    if google {
        for slot in HistoryProjector::gemini_native_signatures(&mut request.items, binding) {
            if slot
                .as_deref()
                .is_some_and(|s| blake3::hash(s.as_bytes()).to_hex().as_str() == hash)
            {
                *slot = None;
            }
        }
    }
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

#[cfg(test)]
mod google_recovery {
    use super::*;
    use serde_json::json;
    use xai_grok_sampling_types::{
        BackendToolCallItem, BackendToolKind, GeminiCodeExecutionItem,
        GeminiInteractionsServerToolItem, ReasoningItemStore, ReplayOverlay, RetryTerminal,
        ToolCall, ToolSpec, build_generate_content_request, build_interactions_stream_request,
        gemini::{ExecutableCode, FunctionCall, Part},
        interactions::Step,
        synthesized_reasoning_item,
    };

    const MODEL: &str = "gemini-3-pro-preview";

    fn encode(mut request: ConversationRequest, route: &ReplayAffinity) -> Value {
        HistoryProjector::project(&mut request, route, &Default::default());
        match route.wire {
            ReplayWire::GenerateContent => json!(build_generate_content_request(&request)),
            ReplayWire::Interactions => json!(build_interactions_stream_request(&request)),
            _ => unreachable!(),
        }
    }

    fn fixture(backend: ApiBackend, keep: bool) -> (ConversationRequest, ReplayAffinity) {
        let mut reasoning = ReasoningItemStore::from(synthesized_reasoning_item("trace"));
        reasoning.source_backend = Some(backend.clone());
        reasoning.encrypted_content = Some("bad-signature".into());
        let kind = if backend == ApiBackend::GenerateContent {
            BackendToolKind::GeminiCodeExecution(GeminiCodeExecutionItem {
                id: "native".into(),
                model_id: MODEL.into(),
                parts: vec![
                    Part {
                        executable_code: Some(ExecutableCode {
                            language: "PYTHON".into(),
                            code: "print(1)".into(),
                            id: None,
                        }),
                        thought_signature: keep.then(|| "other-signature".into()),
                        ..Default::default()
                    },
                    Part {
                        function_call: Some(FunctionCall {
                            id: None,
                            name: "lookup".into(),
                            args: None,
                        }),
                        thought_signature: Some("bad-signature".into()),
                        ..Default::default()
                    },
                ],
            })
        } else {
            BackendToolKind::GeminiInteractionsServerTool(GeminiInteractionsServerToolItem {
                id: "native".into(),
                model_id: MODEL.into(),
                steps: vec![
                    Step::CodeExecutionCall {
                        id: Some("native".into()),
                        arguments: json!({"code":"print(1)"}),
                        signature: keep.then(|| "other-signature".into()),
                    },
                    Step::CodeExecutionResult {
                        call_id: Some("native".into()),
                        result: json!({"output":"1"}),
                        is_error: None,
                        signature: Some("bad-signature".into()),
                    },
                ],
            })
        };
        let mut assistant = ConversationItem::assistant_tool_calls(vec![ToolCall {
            namespace: None,
            id: "call".into(),
            name: "lookup".into(),
            arguments: "{}".into(),
        }]);
        if let ConversationItem::Assistant(a) = &mut assistant {
            a.model_id = Some(MODEL.into());
        }
        let mut request = ConversationRequest::from_items(vec![
            ConversationItem::user("go"),
            ConversationItem::Reasoning(reasoning),
            ConversationItem::BackendToolCall(BackendToolCallItem { kind }),
            assistant,
            ConversationItem::tool_result("call", "ok"),
        ])
        .with_model(MODEL);
        let route = SamplerConfig {
            api_backend: backend,
            api_key: Some("fixture".into()),
            base_url: "https://example.test".into(),
            ..Default::default()
        }
        .replay_affinity(&request);
        HistoryProjector::stamp(&mut request.items, &route, 0, &Default::default());
        (request, route)
    }

    #[test]
    fn gemini_retry_and_commit_strip_only_the_rejected_signature_on_both_wires() {
        for (backend, coordinate, native_only) in [
            (
                ApiBackend::GenerateContent,
                "contents[1].parts[1].thoughtSignature",
                "contents[1].parts[0].thoughtSignature",
            ),
            (
                ApiBackend::Interactions,
                "input[1].signature",
                "input[2].signature",
            ),
        ] {
            for keep in [false, true] {
                let (canonical, route) = fixture(backend.clone(), keep);
                let first = encode(canonical.clone(), &route);
                let bytes = serde_json::to_vec(&first).unwrap();
                assert!(first.to_string().contains("bad-signature"), "{first}");
                let rejected = |param: Option<&str>| {
                    let diagnostic = json!({"error":{"code":"invalid_signature","param":param}});
                    with_gemini_coordinate(
                        rejection(400, diagnostic.to_string().as_bytes()).unwrap(),
                        &bytes,
                    )
                };
                let mut retry = canonical.clone();
                assert!(
                    begin(
                        &mut retry,
                        &rejected(Some("input[999].signature")),
                        &route,
                        2,
                        7
                    )
                    .is_none()
                );
                if keep {
                    assert!(begin(&mut retry, &rejected(None), &route, 2, 7).is_none());
                    let mut native = canonical.clone();
                    assert!(
                        begin(&mut native, &rejected(Some(native_only)), &route, 2, 7).is_some(),
                        "{first}"
                    );
                    let wire = encode(native, &route).to_string();
                    assert!(!wire.contains("other-signature") && wire.contains("bad-signature"));
                }
                let error = rejected(keep.then_some(coordinate));
                let pending = begin(&mut retry, &error, &route, 2, 7).unwrap();
                let second = encode(retry, &route).to_string();
                assert!(!second.contains("bad-signature"));
                assert_eq!(second.contains("other-signature"), keep);
                assert!(second.contains("print(1)") && second.contains("lookup"));
                let mut overlay = ReplayOverlay::default();
                assert!(
                    pending
                        .finish(
                            RetryContext {
                                attempt_id: 2,
                                head: 7,
                                binding: &route
                            },
                            200,
                            RetryTerminal::Completed,
                            &mut overlay,
                        )
                        .accepted
                );
                let mut later = canonical.clone();
                let mut accepted = [ConversationItem::assistant("done")];
                HistoryProjector::stamp(&mut accepted, &route, 0, &overlay);
                later.items.extend(accepted);
                let committed = encode(later, &route).to_string();
                assert!(!committed.contains("bad-signature"));
                assert_eq!(committed.contains("other-signature"), keep);
                assert_eq!(encode(canonical, &route), first);
            }
        }
    }

    #[tokio::test]
    async fn google_http_errors_identify_the_emitted_signature_for_retry() {
        use axum::{Json, Router, http::HeaderMap, routing::post};
        use tokio::net::TcpListener;

        for (backend, coordinate) in [
            (
                ApiBackend::GenerateContent,
                "contents[1].parts[1].thoughtSignature",
            ),
            (ApiBackend::Interactions, "input[1].signature"),
        ] {
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let app =
                Router::new().fallback(post(move |headers: HeaderMap, Json(body): Json<Value>| {
                    let tx = tx.clone();
                    async move {
                        tx.send((headers, body)).unwrap();
                        (
                            reqwest::StatusCode::BAD_REQUEST,
                            Json(json!({"error":{"param":coordinate}})),
                        )
                    }
                }));
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let client = crate::SamplingClient::new(SamplerConfig {
                api_backend: backend.clone(),
                api_key: Some("fixture".into()),
                base_url: format!("http://{}", listener.local_addr().unwrap()),
                model: MODEL.into(),
                ..Default::default()
            })
            .unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let (mut request, _) = fixture(backend.clone(), true);
            let route = client.replay_affinity(&request);
            HistoryProjector::stamp(&mut request.items, &route, 0, &Default::default());
            for first in [true, false] {
                let error = match backend {
                    ApiBackend::GenerateContent => client
                        .conversation_stream_generate_content(request.clone())
                        .await
                        .err(),
                    ApiBackend::Interactions => client
                        .conversation_stream_interactions(request.clone())
                        .await
                        .err(),
                    _ => unreachable!(),
                }
                .unwrap();
                if first {
                    assert!(client.retry_replay(&mut request, &error), "{error:?}");
                }
                let (headers, body) = rx.try_recv().unwrap();
                assert!(!headers.contains_key("anthropic-version"));
                assert_eq!(body.to_string().contains("bad-signature"), first);
                assert!(body.to_string().contains("other-signature"));
            }
            server.abort();
        }
    }

    #[test]
    fn responses_mcp_calls_and_results_keep_server_names_on_both_google_wires() {
        let servers = ["crm", "billing"];
        let calls = servers.map(|server| ToolCall {
            id: server.into(),
            namespace: Some(format!("mcp__{server}")),
            name: "lookup".into(),
            arguments: "{}".into(),
        });
        let tools = servers.map(|server| ToolSpec {
            name: format!("{server}__lookup"),
            namespace: Some(format!("mcp__{server}")),
            description: None,
            parameters: json!({"type":"object"}),
            exposure: xai_grok_sampling_types::ToolExposure::Deferred,
        });
        let mut request = ConversationRequest::from_items(vec![
            ConversationItem::user("lookup"),
            ConversationItem::assistant_tool_calls(calls.into()),
            ConversationItem::tool_result("crm", "first"),
            ConversationItem::tool_result("billing", "second"),
        ])
        .with_model(MODEL)
        .with_tools(tools.into());
        request.tool_search = xai_grok_sampling_types::ToolSearchMode::Client;
        request.deferred_seeds = request.tools.clone();
        let mut source = SamplerConfig {
            api_backend: ApiBackend::Responses,
            api_key: Some("fixture".into()),
            base_url: "https://example.test".into(),
            ..Default::default()
        }
        .replay_affinity(&request);
        HistoryProjector::stamp(&mut request.items, &source, 0, &Default::default());
        source.wire = ReplayWire::GenerateContent;
        let gc = encode(request.clone(), &source);
        source.wire = ReplayWire::Interactions;
        let interactions = encode(request, &source);
        for (i, server) in servers.iter().enumerate() {
            let name = format!("{server}__lookup");
            assert!(
                gc["tools"][0]["functionDeclarations"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|tool| tool["name"] == name)
            );
            assert_eq!(gc["contents"][1]["parts"][i]["functionCall"]["name"], name);
            assert_eq!(
                gc["contents"][2]["parts"][i]["functionResponse"]["name"],
                name
            );
            assert!(
                interactions["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|tool| tool["name"] == name)
            );
            for kind in ["function_call", "function_result"] {
                let step = interactions["input"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|step| step["type"] == kind)
                    .nth(i)
                    .unwrap();
                assert_eq!(step["name"], name);
            }
        }
    }
}
