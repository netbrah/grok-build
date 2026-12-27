//! The unary compact resource has its own request and response schema. It
//! shares projection and authentication with Responses, never its retry loop.
use super::*;
use serde_json::Value;
use xai_grok_sampling_types::conversation::{outbound_lint, projection::model_boundary_class};

impl SamplingClient {
    pub(super) fn cap_compaction(&mut self) {
        self.input_byte_limit = Some(
            self.input_byte_limit
                .unwrap_or(usize::MAX)
                .min(self.compact_byte_limit),
        );
    }

    /// Check the next primary's Messages size limits without requiring a
    /// complete user turn or performing any network or authentication work.
    pub fn check_compacted_messages_caps(
        &self,
        mut request: ConversationRequest,
    ) -> std::result::Result<(), xai_grok_sampling_types::request_validation::RequestValidationError>
    {
        self.apply_defaults_for(&mut request, &ApiBackend::Messages);
        let mut projected = self.project_messages(&request);
        self.apply_message_defaults(&mut projected);
        projected.set_stream(Some(true));
        xai_grok_sampling_types::request_validation::check_messages_request_caps(&projected)
    }

    pub fn supports_codex_compaction(&self) -> bool {
        leased_route_kind_for(self.provider.profile).is_none()
            && self.wire.supports_remote_compaction
            && self.defaults.api_backend == ApiBackend::Responses
            && responses_wire_dialect_for_model_family(self.defaults.model_family)
                == ResponsesWireDialect::Codex
    }

    pub async fn compact_codex_conversation(
        &self,
        mut request: ConversationRequest,
        instructions: &str,
    ) -> Result<CodexRemoteCompactionV2Result> {
        if !self.supports_codex_compaction()
            || request.items.is_empty()
            || request
                .model
                .as_deref()
                .is_some_and(|id| id != self.defaults.model)
        {
            return Err(SamplingError::InvalidConfiguration(
                "compact requires a supported Codex Responses route and nonempty input",
            ));
        }
        self.apply_conversation_defaults(&mut request)?;
        request.drop_orphaned_tool_results();
        xai_grok_sampling_types::apply_enc_affinity_gate(
            &mut request.items,
            self.defaults.enc_affinity_pin.as_deref(),
        );
        let mut body = self.codex_compaction_source(
            &request,
            instructions,
            false,
            &mut DAnchorState::default(),
        )?;
        let headers = compact_headers(&request);
        self.frame_responses(
            &mut body,
            if headers.conv_id.is_empty() {
                headers.session_id
            } else {
                headers.conv_id
            },
            &request.deferred_seed_entries(),
            self.patch_mode(),
        )?;
        Self::reject_violations(outbound_lint::lint_outbound_request(
            model_boundary_class(headers.model_id),
            &body,
        ))?;
        // The compact endpoint is stateless. Generation controls, including
        // store, stream, output caps and tool choice, are not in its schema.
        let object = body
            .as_object_mut()
            .ok_or(SamplingError::InvalidConfiguration("invalid compact body"))?;
        object.retain(|name, _| {
            matches!(
                name.as_str(),
                "model"
                    | "input"
                    | "instructions"
                    | "tools"
                    | "parallel_tool_calls"
                    | "reasoning"
                    | "service_tier"
                    | "prompt_cache_key"
                    | "text"
            )
        });
        if object
            .get("input")
            .and_then(Value::as_array)
            .is_none_or(Vec::is_empty)
        {
            return Err(SamplingError::InvalidConfiguration("empty compact input"));
        }

        self.prepare_bearer().await;
        let SentRequest {
            builder,
            sent_bearer,
        } = self.post(self.endpoint("responses/compact"));
        let builder = headers
            .apply(self, builder)
            .header(ACCEPT, HeaderValue::from_static("application/json"))
            .timeout(std::time::Duration::from_secs(
                CODEX_REMOTE_COMPACTION_V2_TIMEOUT_SECS,
            ));
        let mut client = self.clone();
        client.cap_compaction();
        let built = client.build_json_request(builder, &body).await?;
        let response = self.send(built).await?;
        let status = response.status();
        let metadata = extract_model_metadata(response.headers());
        let bytes = response.bytes().await?;
        if !status.is_success() {
            if let Some(error) =
                self.classify_rejection_with_lease(ApiBackend::Responses, status, Some(false), &bytes)
            {
                return Err(crate::replay::with_responses_coordinate(error, &body));
            }
            if status == reqwest::StatusCode::UNAUTHORIZED {
                self.record_401_attribution(
                    crate::attribution::SamplingConsumer::ResponsesStream,
                    sent_bearer.as_deref(),
                );
                return Err(auth_rejected(
                    "Unauthorized compact request".into(),
                    sent_bearer.as_deref(),
                ));
            }
            return Err(SamplingError::Api {
                status,
                message: user_facing_api_error_message(status, &bytes),
                model_metadata: metadata,
                retry_after_secs: None,
                should_retry: Some(false),
                error_code: parse_error_code(&bytes),
            });
        }
        parse_compaction(serde_json::from_slice(&bytes).map_err(SamplingError::Serialization)?)
    }
}

pub(super) fn compact_headers(request: &ConversationRequest) -> GrokRequestHeaders<'_> {
    GrokRequestHeaders {
        conv_id: request.x_grok_conv_id.as_deref().unwrap_or_default(),
        req_id: request.x_grok_req_id.as_deref().unwrap_or_default(),
        model_id: request.model.as_deref().unwrap_or_default(),
        session_id: request.x_grok_session_id.as_deref().unwrap_or_default(),
        turn_idx: request.x_grok_turn_idx.as_deref(),
        transient_retry: request.x_grok_transient_retry.as_deref(),
        agent_id: request.x_grok_agent_id.as_deref().unwrap_or_default(),
        deployment_id: request.x_grok_deployment_id.as_deref(),
        user_id: request.x_grok_user_id.as_deref(),
    }
}

fn parse_compaction(body: Value) -> Result<CodexRemoteCompactionV2Result> {
    let invalid = || SamplingError::serialization_message("invalid or incomplete compact response");
    // Scan the whole reply for refusals before considering even the first
    // malformed or tool-bearing output. A refusal must never authorize cold.
    if let Some(error) = responses_policy_error("response.completed", &body) {
        return Err(error);
    }
    if body.get("status").is_some_and(|s| s != "completed")
        || body.get("error").is_some_and(|e| !e.is_null())
        || body.get("incomplete_details").is_some_and(|d| !d.is_null())
        || body
            .get("object")
            .is_some_and(|v| v != "response.compaction")
        || (body.get("status").is_none() && body.get("object").is_none())
    {
        return Err(invalid());
    }
    let response_id = body
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(invalid)?;
    let mut native = None;
    let mut summary = String::new();
    for item in body
        .get("output")
        .and_then(Value::as_array)
        .ok_or_else(invalid)?
    {
        if item.get("status").is_some_and(|s| s != "completed") || item.get("tool_calls").is_some()
        {
            return Err(invalid());
        }
        match item.get("type").and_then(Value::as_str) {
            Some("compaction" | "context_compaction") if native.is_none() => {
                if item
                    .get("encrypted_content")
                    .and_then(Value::as_str)
                    .is_none_or(|s| s.trim().is_empty())
                {
                    return Err(invalid());
                }
                native = Some(item.clone());
                if let Some(text) = item.get("summary").and_then(Value::as_str) {
                    summary.push_str(text);
                }
            }
            Some("message") => {
                let assistant = match item.get("role").and_then(Value::as_str) {
                    Some("assistant") => true,
                    Some("user" | "developer" | "system") => false,
                    _ => return Err(invalid()),
                };
                for part in item
                    .get("content")
                    .and_then(Value::as_array)
                    .ok_or_else(invalid)?
                {
                    let kind = part.get("type").and_then(Value::as_str);
                    if assistant && kind == Some("output_text") {
                        summary.push_str(
                            part.get("text")
                                .and_then(Value::as_str)
                                .ok_or_else(invalid)?,
                        );
                    } else if assistant
                        || !matches!(kind, Some("input_text" | "input_image" | "input_file"))
                    {
                        return Err(invalid());
                    }
                }
            }
            _ => return Err(invalid()),
        }
    }
    let mut items = xai_grok_sampling_types::codex_compact_output_to_conversation_items(vec![
        native.ok_or_else(invalid)?,
    ])
    .map_err(SamplingError::serialization_message)?;
    Ok(CodexRemoteCompactionV2Result {
        summary: (!summary.trim().is_empty()).then_some(summary),
        compaction_item: items.pop().ok_or_else(invalid)?,
        response_id: response_id.to_owned(),
        usage: body
            .get("usage")
            .filter(|u| !u.is_null())
            .cloned()
            .map(normalize_codex_remote_compaction_usage)
            .transpose()?,
    })
}

// Some wires report a hosted call or an arguments delta only in an
// intermediate event. Keep reading through the terminal so a later refusal
// takes precedence over those frames.
pub(super) struct SummaryCheck {
    compact: bool,
    invalid: AtomicBool,
}

impl SummaryCheck {
    pub fn new(compact: bool) -> Self {
        Self {
            compact,
            invalid: AtomicBool::new(false),
        }
    }

    pub fn inspect<'a, T: Send + 'a>(
        &'a self,
        raw: BoxStream<'a, Result<T>>,
        valid: fn(&T) -> bool,
    ) -> BoxStream<'a, Result<T>> {
        if !self.compact {
            return raw;
        }
        raw.inspect(move |event| {
            if let Ok(frame) = event
                && !valid(frame)
            {
                self.invalid.store(true, Ordering::Relaxed);
            }
        })
        .boxed()
    }

    pub fn finish(&self, response: &ConversationResponse) -> Result<()> {
        use xai_grok_sampling_types::StopReason;
        if !self.compact
            || matches!(
                response.stop_reason,
                Some(StopReason::ContentFilter | StopReason::ContextWindowExceeded)
            )
        {
            return Ok(());
        }
        if self.invalid.load(Ordering::Relaxed) || response.completed_text().is_none() {
            return Err(SamplingError::serialization_message(
                "expected a complete, tool-free text summary",
            ));
        }
        Ok(())
    }
}

pub(super) fn chat_summary(chunk: &ChatCompletionChunk) -> bool {
    chunk.choices.iter().all(|choice| {
        choice.delta.tool_calls.is_empty()
            && choice.delta.tool_call_id.is_none()
            && matches!(
                choice.finish_reason,
                None | Some(xai_grok_sampling_types::FinishReason::Stop)
            )
    })
}

pub(super) fn messages_summary(event: &messages::MessageStreamEvent) -> bool {
    use messages::{ContentBlock as Block, MessageStreamEvent as Event};
    let text = |block: &Block| {
        matches!(
            block,
            Block::Text { .. } | Block::Thinking { .. } | Block::RedactedThinking { .. }
        )
    };
    match event {
        Event::MessageStart { message } => message.content.iter().all(text),
        Event::ContentBlockStart { content_block, .. } => text(content_block),
        Event::ContentBlockDelta {
            delta: messages::StreamDelta::InputJsonDelta { .. },
            ..
        } => false,
        _ => true,
    }
}

pub(super) fn responses_summary(frame: &ResponsesStreamItem) -> bool {
    use rs::ResponseStreamEvent as Event;
    let text = |item: &rs::OutputItem| {
        matches!(
            item,
            rs::OutputItem::Message(_) | rs::OutputItem::Reasoning(_)
        )
    };
    let ResponsesStreamItem::Event(event) = frame else {
        return true;
    };
    match event {
        Event::ResponseOutputItemAdded(added) => text(&added.item),
        Event::ResponseOutputItemDone(done) => text(&done.item),
        Event::ResponseCompleted(done) => done.response.output.iter().all(text),
        Event::ResponseCreated(_)
        | Event::ResponseInProgress(_)
        | Event::ResponseQueued(_)
        | Event::ResponseOutputTextDelta(_)
        | Event::ResponseOutputTextDone(_)
        | Event::ResponseOutputTextAnnotationAdded(_)
        | Event::ResponseContentPartAdded(_)
        | Event::ResponseContentPartDone(_)
        | Event::ResponseReasoningTextDelta(_)
        | Event::ResponseReasoningTextDone(_)
        | Event::ResponseReasoningSummaryTextDelta(_)
        | Event::ResponseReasoningSummaryTextDone(_)
        | Event::ResponseReasoningSummaryPartAdded(_)
        | Event::ResponseReasoningSummaryPartDone(_) => true,
        _ => false,
    }
}

pub(super) fn generate_content_summary(frame: &GenerateContentResponse) -> bool {
    frame.candidates.iter().all(|candidate| {
        matches!(candidate.finish_reason, None | Some(FinishReason::Stop))
            && candidate.content.iter().flat_map(|c| &c.parts).all(|part| {
                part.function_call.is_none()
                    && part.function_response.is_none()
                    && part.executable_code.is_none()
                    && part.code_execution_result.is_none()
                    && part.inline_data.is_none()
                    && part.file_data.is_none()
            })
    })
}

pub(super) fn interactions_summary(frame: &InteractionsSseEvent) -> bool {
    use xai_grok_sampling_types::interactions::{Step, StepDelta};
    frame
        .step
        .iter()
        .chain(frame.interaction.iter().flat_map(|i| &i.steps))
        .all(|step| matches!(step, Step::ModelOutput { .. } | Step::Thought { .. }))
        && matches!(
            frame.delta,
            None | Some(
                StepDelta::Text { .. }
                    | StepDelta::ThoughtSummary { .. }
                    | StepDelta::ThoughtSignature { .. }
            )
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn codex_compact_requires_one_native_item_and_keeps_refusal_terminal() {
        let native = json!({"type":"compaction","encrypted_content":"opaque"});
        let tool = json!({"type":"function_call","name":"read"});
        let refused = json!({"type":"message","role":"assistant","content":[{"type":"refusal","refusal":"no"}]});
        let parse = |output| {
            parse_compaction(json!({"id":"one","object":"response.compaction","output":output}))
        };
        let opaque = parse(json!([native])).unwrap();
        assert_eq!(opaque.summary, None);
        for invalid in [
            json!([]),
            json!([native, native]),
            json!([tool, native]),
            json!([{"type":"compaction","encrypted_content":""}]),
        ] {
            assert!(parse(invalid).is_err());
        }
        assert!(
            parse(json!([tool, refused, native]))
                .unwrap_err()
                .is_policy_refusal()
        );
        assert!(
            parse_compaction(json!({"id":"one","status":"incomplete","output":[native]})).is_err()
        );
        assert!(parse_compaction(json!({"id":"one","status":"incomplete","incomplete_details":{"reason":"content_filter"}})).unwrap_err().is_policy_refusal());
    }
}
