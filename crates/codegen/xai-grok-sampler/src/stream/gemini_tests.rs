//! Tests for the Gemini `streamGenerateContent` Layer-2 transform.
//! `#[path = "gemini_tests.rs"] mod tests;` in gemini.rs wires them in.

use super::*;
use futures_util::stream;
use std::pin::pin;
use xai_grok_sampling_types::gemini::{
    Candidate, Content, FunctionCall, Part, PromptFeedback, UsageMetadata,
};

fn rid() -> RequestId {
    RequestId::from("gemini-test")
}

async fn collect(s: impl Stream<Item = SamplingEvent>) -> Vec<SamplingEvent> {
    let mut out = Vec::new();
    let mut s = pin!(s);
    while let Some(ev) = s.next().await {
        out.push(ev);
    }
    out
}

async fn run(chunks: Vec<GenerateContentResponse>) -> Vec<SamplingEvent> {
    run_for_model(chunks, "gemini-2.5-pro-preview-06-05").await
}

async fn run_for_model(chunks: Vec<GenerateContentResponse>, model: &str) -> Vec<SamplingEvent> {
    let raw = stream::iter(chunks.into_iter().map(Ok::<_, SamplingError>)).boxed();
    collect(stream_generate_content(
        raw,
        None,
        model.to_owned(),
        rid(),
        Duration::from_secs(60),
    ))
    .await
}

fn chunk(parts: Vec<Part>, finish: Option<FinishReason>) -> GenerateContentResponse {
    GenerateContentResponse {
        candidates: vec![Candidate {
            content: Some(Content::model(parts)),
            finish_reason: finish,
            finish_message: None,
            index: Some(0),
            continuation_token: None,
        }],
        prompt_feedback: None,
        usage_metadata: None,
        model_version: Some("gemini-2.5-pro-preview-06-05".into()),
        response_id: Some("resp_1".into()),
    }
}

fn usage(prompt: u32, candidates: u32, thoughts: u32, cached: u32) -> UsageMetadata {
    UsageMetadata {
        prompt_token_count: prompt,
        candidates_token_count: candidates,
        total_token_count: prompt + candidates + thoughts,
        thoughts_token_count: thoughts,
        cached_content_token_count: cached,
        tool_use_prompt_token_count: 0,
    }
}

fn call(name: &str, args: serde_json::Value) -> Part {
    Part::function_call(FunctionCall {
        id: None,
        name: name.into(),
        args: Some(args),
    })
}

fn completed(events: &[SamplingEvent]) -> &ConversationResponse {
    match events.last() {
        Some(SamplingEvent::Completed { response, .. }) => response,
        other => panic!("expected Completed terminal, got {other:?}"),
    }
}

fn failed_type(events: &[SamplingEvent]) -> String {
    match events.last() {
        Some(SamplingEvent::Failed { error, .. }) => error.message.clone(),
        other => panic!("expected Failed terminal, got {other:?}"),
    }
}

fn reasoning_of(resp: &ConversationResponse) -> Option<&rs::ReasoningItem> {
    resp.items.iter().find_map(|i| match i {
        ConversationItem::Reasoning(r) => Some(&r.item),
        _ => None,
    })
}

#[tokio::test]
async fn requested_model_owns_signature_replay_even_when_the_resolved_name_differs() {
    for model in ["gemini-flash-latest", "prod-coder"] {
        for resolved in [Some("gemini-3.5-flash"), None] {
            let mut response_chunk = chunk(
                vec![call("lookup", serde_json::json!({})).with_thought_signature("SIG_ALIAS")],
                Some(FinishReason::Stop),
            );
            response_chunk.model_version = resolved.map(str::to_owned);
            let events = run_for_model(vec![response_chunk], model).await;
            let response = completed(&events);
            let assistant = response.assistant().unwrap();
            assert_eq!(assistant.model_id.as_deref(), Some(model));

            let mut items = vec![ConversationItem::user("go")];
            items.extend(response.items.clone());
            items.push(ConversationItem::tool_result(
                assistant.tool_calls[0].id.as_ref(),
                "result",
            ));
            let mut request =
                xai_grok_sampling_types::ConversationRequest::from_items(items).with_model(model);
            let projected =
                xai_grok_sampling_types::conversation::build_generate_content_request(&request);
            assert_eq!(
                projected.contents[1].parts[0].thought_signature.as_deref(),
                Some("SIG_ALIAS")
            );

            request.model = Some("gemini-4-argon".into());
            let switched =
                xai_grok_sampling_types::conversation::build_generate_content_request(&request);
            assert_eq!(
                switched.contents[1].parts[0].thought_signature.as_deref(),
                Some(xai_grok_sampling_types::gemini::SKIP_THOUGHT_SIGNATURE_VALIDATOR)
            );
        }
    }
}

#[tokio::test]
async fn text_stream_concatenates_deltas_and_completes_with_stop() {
    let mut last = chunk(vec![Part::text(" world")], Some(FinishReason::Stop));
    last.usage_metadata = Some(usage(10, 5, 0, 0));
    let events = run(vec![chunk(vec![Part::text("Hello")], None), last]).await;

    assert!(matches!(events[0], SamplingEvent::StreamStarted { .. }));
    assert!(matches!(events[1], SamplingEvent::FirstToken { .. }));
    let texts: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            SamplingEvent::ChannelToken {
                channel: SamplingChannel::Text,
                text,
                ..
            } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(texts, ["Hello", " world"]);

    let resp = completed(&events);
    assert_eq!(resp.stop_reason, Some(StopReason::Stop));
    assert_eq!(resp.raw_stop_reason.as_deref(), Some("STOP"));
    assert_eq!(resp.message_id.as_deref(), Some("resp_1"));
    assert_eq!(resp.message_chunks_emitted, 2);
    let a = resp.assistant().expect("assistant item");
    assert_eq!(&*a.content, "Hello world");
    assert_eq!(a.model_id.as_deref(), Some("gemini-2.5-pro-preview-06-05"));
    assert!(
        reasoning_of(resp).is_none(),
        "no thoughts, no signature ⇒ no reasoning item"
    );
    let u = resp.usage.as_ref().unwrap();
    assert_eq!(
        (u.prompt_tokens, u.completion_tokens, u.total_tokens),
        (10, 5, 15)
    );
}

#[tokio::test]
async fn thoughts_stream_on_reasoning_channel_and_signature_lands_on_reasoning_item() {
    let events = run(vec![
        chunk(vec![Part::thought("Let me think")], None),
        chunk(vec![Part::thought(" harder.")], None),
        chunk(
            vec![Part::text("Answer.").with_thought_signature("SIG_TEXT")],
            Some(FinishReason::Stop),
        ),
    ])
    .await;

    let reasoning: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            SamplingEvent::ChannelToken {
                channel: SamplingChannel::Reasoning,
                text,
                ..
            } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(reasoning, ["Let me think", " harder."]);
    assert!(
        events.iter().any(|e| matches!(
            e,
            SamplingEvent::ReasoningCompleted { signature, .. } if signature == "SIG_TEXT"
        )),
        "signature surfaced as ReasoningCompleted"
    );

    let resp = completed(&events);
    assert_eq!(resp.items.len(), 2);
    assert!(matches!(resp.items[0], ConversationItem::Reasoning(_)));
    assert!(matches!(resp.items[1], ConversationItem::Assistant(_)));
    let r = reasoning_of(resp).unwrap();
    assert_eq!(r.id.as_deref(), Some(""));
    assert_eq!(r.encrypted_content.as_deref(), Some("SIG_TEXT"));
    let rs::SummaryPart::SummaryText(t) = &r.summary[0];
    assert_eq!(t.text, "Let me think harder.");
    assert_eq!(
        resp.message_chunks_emitted, 1,
        "thoughts are not message chunks"
    );
}

#[tokio::test]
async fn function_call_mints_local_id_and_carries_first_call_signature() {
    let events = run(vec![
        chunk(vec![Part::thought("plan")], None),
        chunk(
            vec![
                call("read_file", serde_json::json!({"path": "a.rs"}))
                    .with_thought_signature("SIG_CALL"),
                call("read_file", serde_json::json!({"path": "b.rs"})),
            ],
            Some(FinishReason::Stop),
        ),
    ])
    .await;

    let deltas: Vec<(u32, Option<String>, Option<String>)> = events
        .iter()
        .filter_map(|e| match e {
            SamplingEvent::ToolCallDelta {
                tool_index,
                id,
                name,
                arguments_delta,
                ..
            } => {
                assert_eq!(name.as_deref(), Some("read_file"));
                Some((*tool_index, id.clone(), arguments_delta.clone()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(deltas.len(), 2);
    assert_eq!(deltas[0].0, 0);
    assert_eq!(deltas[1].0, 1);
    assert!(deltas[0].1.as_deref().unwrap().starts_with("call_"));
    assert_ne!(deltas[0].1, deltas[1].1, "ids are unique per call");
    assert_eq!(deltas[0].2.as_deref(), Some(r#"{"path":"a.rs"}"#));

    let resp = completed(&events);
    assert_eq!(resp.stop_reason, Some(StopReason::ToolCalls));
    let a = resp.assistant().unwrap();
    assert_eq!(a.tool_calls.len(), 2);
    assert_eq!(&*a.tool_calls[1].arguments, r#"{"path":"b.rs"}"#);
    assert_eq!(
        reasoning_of(resp).unwrap().encrypted_content.as_deref(),
        Some("SIG_CALL")
    );
}

#[tokio::test]
async fn wire_function_call_id_is_kept_unless_empty_or_duplicated() {
    fn call_with_id(id: Option<&str>, name: &str) -> Part {
        Part::function_call(FunctionCall {
            id: id.map(str::to_owned),
            name: name.into(),
            args: Some(serde_json::json!({})),
        })
    }
    let events = run(vec![chunk(
        vec![
            call_with_id(Some("function-call-1"), "a"),
            call_with_id(Some("function-call-1"), "b"),
            call_with_id(Some(""), "c"),
            call_with_id(None, "d"),
        ],
        Some(FinishReason::Stop),
    )])
    .await;
    let resp = completed(&events);
    let ids: Vec<&str> = resp
        .assistant()
        .unwrap()
        .tool_calls
        .iter()
        .map(|tc| &*tc.id)
        .collect();
    assert_eq!(ids[0], "function-call-1", "the wire's own id is stored");
    assert!(
        ids[1].starts_with("call_") && ids[2].starts_with("call_") && ids[3].starts_with("call_"),
        "a duplicated, empty or absent id is replaced by a minted one: {ids:?}"
    );
    let unique: std::collections::HashSet<&str> = ids.iter().copied().collect();
    assert_eq!(unique.len(), 4);
    let delta_ids: Vec<Option<String>> = events
        .iter()
        .filter_map(|e| match e {
            SamplingEvent::ToolCallDelta { id, .. } => Some(id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        delta_ids[0].as_deref(),
        Some("function-call-1"),
        "the delta announces the stored id"
    );
}

#[tokio::test]
async fn first_call_signature_wins_over_a_later_text_signature() {
    let events = run(vec![chunk(
        vec![
            Part::text("ok").with_thought_signature("SIG_TEXT"),
            call("a", serde_json::json!({})).with_thought_signature("SIG_A"),
            call("b", serde_json::json!({})).with_thought_signature("SIG_B"),
        ],
        Some(FinishReason::Stop),
    )])
    .await;
    let resp = completed(&events);
    assert_eq!(
        reasoning_of(resp).unwrap().encrypted_content.as_deref(),
        Some("SIG_A")
    );
}

#[tokio::test]
async fn function_call_without_args_serializes_empty_object() {
    let events = run(vec![chunk(
        vec![Part::function_call(FunctionCall {
            id: None,
            name: "noop".into(),
            args: None,
        })],
        Some(FinishReason::Stop),
    )])
    .await;
    let resp = completed(&events);
    assert_eq!(&*resp.assistant().unwrap().tool_calls[0].arguments, "{}");
    assert!(reasoning_of(resp).is_none());
}

#[tokio::test]
async fn max_tokens_maps_to_length_even_with_calls() {
    let events = run(vec![chunk(
        vec![Part::text("partial"), call("a", serde_json::json!({}))],
        Some(FinishReason::MaxTokens),
    )])
    .await;
    let resp = completed(&events);
    assert_eq!(resp.stop_reason, Some(StopReason::Length));
    assert_eq!(resp.raw_stop_reason.as_deref(), Some("MAX_TOKENS"));
}

#[tokio::test]
async fn prompt_block_precedes_stop_and_malformed_tool_arguments() {
    let mut response = chunk(
        vec![call("search", serde_json::json!("not an object"))],
        Some(FinishReason::Stop),
    );
    response.prompt_feedback = Some(PromptFeedback {
        block_reason: Some("SAFETY".into()),
        block_reason_message: None,
    });
    let events = run(vec![response]).await;
    let response = completed(&events);
    assert_eq!(response.stop_reason, Some(StopReason::ContentFilter));
    assert!(response.tool_calls().is_empty());
    assert!(
        !events
            .iter()
            .any(|ev| matches!(ev, SamplingEvent::ToolCallDelta { .. }))
    );
}

#[tokio::test]
async fn safety_finish_maps_to_content_filter_with_message() {
    let mut c = chunk(vec![], Some(FinishReason::Safety));
    c.candidates[0].finish_message = Some("harm category".into());
    let events = run(vec![c]).await;
    let resp = completed(&events);
    assert_eq!(resp.stop_reason, Some(StopReason::ContentFilter));
    assert_eq!(resp.stop_message.as_deref(), Some("harm category"));
    assert_eq!(resp.raw_stop_reason.as_deref(), Some("SAFETY"));
}

#[tokio::test]
async fn prompt_block_without_candidates_is_a_content_filter_terminal() {
    let events = run(vec![GenerateContentResponse {
        candidates: vec![],
        prompt_feedback: Some(PromptFeedback {
            block_reason: Some("PROHIBITED_CONTENT".into()),
            block_reason_message: None,
        }),
        usage_metadata: Some(usage(7, 0, 0, 0)),
        model_version: None,
        response_id: None,
    }])
    .await;
    let resp = completed(&events);
    assert_eq!(resp.stop_reason, Some(StopReason::ContentFilter));
    assert_eq!(
        resp.raw_stop_reason.as_deref(),
        Some("BLOCKED_PROHIBITED_CONTENT")
    );
    assert_eq!(
        resp.stop_message.as_deref(),
        Some("prompt blocked: PROHIBITED_CONTENT")
    );
    let a = resp.assistant().unwrap();
    assert!(a.content.is_empty());
    assert_eq!(
        a.model_id.as_deref(),
        Some("gemini-2.5-pro-preview-06-05"),
        "the requested identity is known even without a provider modelVersion"
    );
}

#[tokio::test]
async fn malformed_function_call_fails_the_stream() {
    let events = run(vec![chunk(
        vec![Part::text("x")],
        Some(FinishReason::MalformedFunctionCall),
    )])
    .await;
    let msg = failed_type(&events);
    assert!(msg.contains("malformed_model_output"), "{msg}");
}

#[tokio::test]
async fn unknown_finish_reason_fails_closed() {
    let events = run(vec![chunk(
        vec![Part::text("x")],
        Some(FinishReason::Unknown("SOME_NEW_REASON".into())),
    )])
    .await;
    assert!(failed_type(&events).contains("unrecognized generateContent finishReason"));
}

#[tokio::test]
async fn empty_stream_fails_truncated() {
    let events = run(vec![]).await;
    assert_eq!(events.len(), 2);
    let msg = failed_type(&events);
    assert!(msg.contains("stream_truncated"), "{msg}");
}

#[tokio::test]
async fn stream_without_finish_reason_fails_truncated() {
    let events = run(vec![chunk(vec![Part::text("cut")], None)]).await;
    let msg = failed_type(&events);
    assert!(msg.contains("stream_truncated"), "{msg}");
}

#[tokio::test]
async fn unfinished_terminal_reasons_cannot_complete_a_turn() {
    for reason in [
        FinishReason::Continuation,
        FinishReason::FinishReasonUnspecified,
    ] {
        let events = run(vec![chunk(vec![Part::text("unfinished")], Some(reason))]).await;
        let message = failed_type(&events);
        assert!(message.contains("stream_truncated"), "{message}");
    }
}

#[tokio::test]
async fn transport_error_mid_stream_fails() {
    let raw = stream::iter(vec![
        Ok(chunk(vec![Part::text("a")], None)),
        Err(SamplingError::EventStreamError("boom".into())),
    ])
    .boxed();
    let events = collect(stream_generate_content(
        raw,
        None,
        "gemini-3.5-flash".into(),
        rid(),
        Duration::from_secs(60),
    ))
    .await;
    assert!(matches!(events.last(), Some(SamplingEvent::Failed { .. })));
}

#[tokio::test]
async fn idle_timeout_fails_the_stream() {
    let raw = stream::pending::<Result<GenerateContentResponse, SamplingError>>().boxed();
    let events = collect(stream_generate_content(
        raw,
        None,
        "gemini-3.5-flash".into(),
        rid(),
        Duration::from_millis(20),
    ))
    .await;
    match events.last() {
        Some(SamplingEvent::Failed { error, .. }) => {
            assert!(
                error.message.to_lowercase().contains("idle"),
                "{}",
                error.message
            );
        }
        other => panic!("expected Failed, got {other:?}"),
    }
}

#[tokio::test]
async fn usage_is_cumulative_last_wins_and_counts_thoughts_in_completion() {
    let mut c1 = chunk(vec![Part::thought("t")], None);
    c1.usage_metadata = Some(usage(100, 1, 1, 0));
    let mut c2 = chunk(vec![Part::text("x")], Some(FinishReason::Stop));
    c2.usage_metadata = Some(usage(100, 20, 30, 40));
    let events = run(vec![c1, c2]).await;
    let u = completed(&events).usage.clone().unwrap();
    assert_eq!(u.prompt_tokens, 100);
    assert_eq!(u.completion_tokens, 50);
    assert_eq!(u.total_tokens, 150);
    assert_eq!(u.reasoning_tokens, 30);
    assert_eq!(u.cached_prompt_tokens, 40);
}

#[tokio::test]
async fn usage_recovers_prompt_from_total_and_clamps_cached_to_prompt() {
    let mut c = chunk(vec![Part::text("x")], Some(FinishReason::Stop));
    c.usage_metadata = Some(UsageMetadata {
        prompt_token_count: 0,
        candidates_token_count: 20,
        total_token_count: 150,
        thoughts_token_count: 30,
        cached_content_token_count: 500,
        tool_use_prompt_token_count: 0,
    });
    let events = run(vec![c]).await;
    let u = completed(&events).usage.clone().unwrap();
    assert_eq!(u.prompt_tokens, 100, "total − candidates − thoughts");
    assert_eq!(u.completion_tokens, 50);
    assert_eq!(u.total_tokens, 150);
    assert_eq!(u.cached_prompt_tokens, 100, "cached is a subset of prompt");
}

#[tokio::test]
async fn native_code_execution_usage_counts_sandbox_prompt_once() {
    for (metadata, prompt_tokens, total_tokens) in [
        (
            serde_json::json!({
                "promptTokenCount": 31,
                "candidatesTokenCount": 197,
                "totalTokenCount": 402,
                "toolUsePromptTokenCount": 174,
            }),
            205,
            402,
        ),
        (
            serde_json::json!({
                "candidatesTokenCount": 197,
                "totalTokenCount": 402,
                "toolUsePromptTokenCount": 174,
            }),
            205,
            402,
        ),
        (
            serde_json::json!({
                "promptTokenCount": 31,
                "candidatesTokenCount": 197,
                "toolUsePromptTokenCount": 174,
            }),
            205,
            402,
        ),
        (
            serde_json::json!({
                "candidatesTokenCount": 197,
                "toolUsePromptTokenCount": 174,
            }),
            174,
            371,
        ),
    ] {
        let mut c = chunk(vec![Part::text("x")], Some(FinishReason::Stop));
        c.usage_metadata = Some(serde_json::from_value(metadata.clone()).unwrap());
        let events = run(vec![c]).await;
        assert_eq!(
            completed(&events).usage,
            Some(TokenUsage {
                prompt_tokens,
                completion_tokens: 197,
                total_tokens,
                ..Default::default()
            }),
            "wire usage {metadata}",
        );
    }
}

#[tokio::test]
async fn native_code_execution_usage_keeps_last_cumulative_counts() {
    let mut first = chunk(vec![Part::thought("t")], None);
    first.usage_metadata = Some(UsageMetadata {
        total_token_count: 17,
        tool_use_prompt_token_count: 5,
        ..usage(10, 2, 0, 0)
    });
    let mut last = chunk(vec![Part::text("x")], Some(FinishReason::Stop));
    last.usage_metadata = Some(UsageMetadata {
        total_token_count: 402,
        tool_use_prompt_token_count: 174,
        ..usage(31, 197, 0, 40)
    });
    let events = run(vec![first, last]).await;
    assert_eq!(
        completed(&events).usage,
        Some(TokenUsage {
            prompt_tokens: 205,
            completion_tokens: 197,
            total_tokens: 402,
            cached_prompt_tokens: 40,
            ..Default::default()
        }),
    );
}

#[tokio::test]
async fn native_code_execution_usage_saturates_counts() {
    let mut c = chunk(vec![Part::text("x")], Some(FinishReason::Stop));
    c.usage_metadata = Some(UsageMetadata {
        prompt_token_count: u32::MAX - 1,
        candidates_token_count: u32::MAX - 1,
        total_token_count: 0,
        thoughts_token_count: 2,
        cached_content_token_count: u32::MAX,
        tool_use_prompt_token_count: 174,
    });
    let events = run(vec![c]).await;
    assert_eq!(
        completed(&events).usage,
        Some(TokenUsage {
            prompt_tokens: u32::MAX,
            completion_tokens: u32::MAX,
            total_tokens: u32::MAX,
            reasoning_tokens: 2,
            cached_prompt_tokens: u32::MAX,
            ..Default::default()
        }),
    );
}

#[tokio::test]
async fn model_metadata_is_forwarded_after_stream_started() {
    let raw = stream::iter(vec![Ok(chunk(
        vec![Part::text("a")],
        Some(FinishReason::Stop),
    ))])
    .boxed();
    let md = ResponseModelMetadata {
        context_window: Some(1_000_000),
        ..Default::default()
    };
    let events = collect(stream_generate_content(
        raw,
        Some(md),
        "gemini-3.5-flash".into(),
        rid(),
        Duration::from_secs(60),
    ))
    .await;
    assert!(matches!(events[0], SamplingEvent::StreamStarted { .. }));
    assert!(matches!(events[1], SamplingEvent::ModelMetadata { .. }));
}

#[test]
fn heartbeat_classification() {
    use crate::span_timing::ItemClass;
    use crate::stream_classify::generate_content_chunk_class;

    // Liveness-only frames must not release the first-content hold.
    assert!(matches!(
        generate_content_chunk_class(&GenerateContentResponse::default()),
        ItemClass::Other
    ));
    assert!(matches!(
        generate_content_chunk_class(&chunk(vec![], None)),
        ItemClass::Other
    ));
    assert!(matches!(
        generate_content_chunk_class(&chunk(vec![Part::text("a")], None)),
        ItemClass::Content
    ));
    assert!(matches!(
        generate_content_chunk_class(&chunk(vec![], Some(FinishReason::Stop))),
        ItemClass::End
    ));
    let blocked = GenerateContentResponse {
        prompt_feedback: Some(PromptFeedback {
            block_reason: Some("SAFETY".into()),
            block_reason_message: None,
        }),
        ..Default::default()
    };
    assert!(matches!(
        generate_content_chunk_class(&blocked),
        ItemClass::End
    ));
}

fn native_code_parts() -> Vec<Part> {
    serde_json::from_value(serde_json::json!([
        {"text": "Computing. "},
        {"executableCode": {"language": "PYTHON", "code": "print(21)", "id": "exec_1"}, "thoughtSignature": "SIG_CODE_1"},
        {"codeExecutionResult": {"outcome": "OUTCOME_OK", "output": "21\n", "id": "exec_1"}},
        {"text": "Doubling. "},
        {"executableCode": {"language": "PYTHON", "code": "print(21 * 2)", "id": "exec_2"}, "thoughtSignature": "SIG_CODE_2"},
        {"codeExecutionResult": {"outcome": "OUTCOME_OK", "output": "42\n", "id": "exec_2"}, "thoughtSignature": "SIG_RESULT_2"},
        {"text": "42", "thoughtSignature": "SIG_FINAL"}
    ]))
    .unwrap()
}

fn replay_native_parts(response: &ConversationResponse, model: &str) -> Vec<Part> {
    let saved = serde_json::to_string(&response.items).unwrap();
    let reloaded: Vec<ConversationItem> = serde_json::from_str(&saved).unwrap();
    let mut items = vec![ConversationItem::user("compute")];
    items.extend(reloaded);
    items.push(ConversationItem::user("use the earlier result"));
    let request = xai_grok_sampling_types::ConversationRequest::from_items(items).with_model(model);
    let body = xai_grok_sampling_types::conversation::build_generate_content_request(&request);
    body.contents
        .into_iter()
        .filter(|content| content.role.as_deref() == Some("model"))
        .flat_map(|content| content.parts)
        .collect()
}

#[tokio::test]
async fn native_code_execution_persists_and_replays_ordered_parts_after_reload() {
    let original = native_code_parts();
    let mut chunks: Vec<_> = original
        .iter()
        .cloned()
        .map(|part| chunk(vec![part], None))
        .collect();
    chunks.push(chunk(vec![], Some(FinishReason::Stop)));
    let events = run_for_model(chunks, "gemini-3.8-flash").await;
    let response = completed(&events);
    let backend: Vec<_> = response
        .items
        .iter()
        .filter_map(|item| match item {
            ConversationItem::BackendToolCall(call) => Some(call),
            _ => None,
        })
        .collect();
    assert_eq!(backend.len(), 1, "native execution must survive storage");
    assert_eq!(backend[0].id(), "exec_1");
    assert!(
        backend[0]
            .text_summary()
            .starts_with("[backend code_interpreter]")
    );
    assert_eq!(response.stop_reason, Some(StopReason::Stop));
    assert!(response.assistant().unwrap().tool_calls.is_empty());
    assert_eq!(
        &*response.assistant().unwrap().content,
        "Computing. Doubling. 42"
    );
    assert_eq!(replay_native_parts(response, "gemini-3.8-flash"), original);
}

#[tokio::test]
async fn native_code_execution_failed_result_uses_backend_card_without_moving_signature() {
    let original: Vec<Part> = serde_json::from_value(serde_json::json!([
        {"executableCode": {"language": "PYTHON", "code": "raise ValueError()", "id": "failed_1"}, "thoughtSignature": "SIG_ONLY_CODE"},
        {"codeExecutionResult": {"outcome": "OUTCOME_FAILED", "id": "failed_1"}}
    ]))
    .unwrap();
    let events = run_for_model(
        vec![chunk(original.clone(), Some(FinishReason::Stop))],
        "gemini-3.8-flash",
    )
    .await;
    assert!(events.iter().any(|event| matches!(
        event,
        SamplingEvent::BackendToolCallStarted { call_id, name, .. }
            if call_id == "failed_1" && name == "code_interpreter"
    )));
    let result = events
        .iter()
        .find_map(|event| match event {
            SamplingEvent::BackendToolCallCompleted {
                call_id,
                name,
                result,
                ..
            } if call_id == "failed_1" && name == "code_interpreter" => result.as_ref(),
            _ => None,
        })
        .expect("a native result must complete the backend card");
    assert_eq!(result["status"], "failed");
    assert_eq!(result["outcome"], "OUTCOME_FAILED");
    assert!(result.get("output").is_none());
    let response = completed(&events);
    assert!(response.assistant().unwrap().tool_calls.is_empty());
    assert!(reasoning_of(response).is_none());
    assert_eq!(response.empty_reason(), None);
    assert_eq!(replay_native_parts(response, "gemini-3.8-flash"), original);
}

#[tokio::test]
async fn native_code_execution_missing_ids_round_trip_without_minting_wire_ids() {
    let original: Vec<Part> = serde_json::from_value(serde_json::json!([
        {"executableCode": {"language": "PYTHON", "code": "print(42)"}, "thoughtSignature": "SIG_CODE"},
        {"codeExecutionResult": {"outcome": "OUTCOME_OK", "output": "42\n"}}
    ]))
    .unwrap();
    let events = run_for_model(
        vec![chunk(original.clone(), Some(FinishReason::Stop))],
        "gemini-3.8-flash",
    )
    .await;
    let started = events
        .iter()
        .find_map(|event| match event {
            SamplingEvent::BackendToolCallStarted { call_id, .. } => Some(call_id),
            _ => None,
        })
        .expect("backend card must start without a provider id");
    let finished = events
        .iter()
        .find_map(|event| match event {
            SamplingEvent::BackendToolCallCompleted { call_id, .. } => Some(call_id),
            _ => None,
        })
        .expect("backend card must finish without a provider id");
    assert!(!started.is_empty());
    assert_eq!(started, finished);
    assert_eq!(
        replay_native_parts(completed(&events), "gemini-3.8-flash"),
        original
    );
}

#[tokio::test]
async fn native_code_execution_switch_strips_only_foreign_backend_archive() {
    use xai_grok_sampling_types::conversation::SearchAdmission;
    use xai_grok_sampling_types::conversation::projection::{
        Boundary, TargetRoute, model_boundary_class, project_switch_history,
    };
    use xai_grok_sampling_types::{ApiBackend, ToolSpec};

    let original = native_code_parts();
    let events = run_for_model(
        vec![chunk(original.clone(), Some(FinishReason::Stop))],
        "gemini-3.8-flash",
    )
    .await;
    let response = completed(&events);
    for (model, backend, boundary, retained) in [
        (
            "gemini-3.8-flash",
            ApiBackend::GenerateContent,
            Boundary::VLLenient,
            true,
        ),
        (
            "gemini-3.8-flash",
            ApiBackend::GenerateContent,
            Boundary::Vertex,
            true,
        ),
        (
            "gemini-4-argon",
            ApiBackend::GenerateContent,
            Boundary::VLLenient,
            false,
        ),
        (
            "claude-opus-5.5",
            ApiBackend::Messages,
            model_boundary_class("claude-opus-5.5"),
            false,
        ),
        (
            "grok-4.7",
            ApiBackend::Responses,
            Boundary::VLLenient,
            false,
        ),
        (
            "qwen-3.8",
            ApiBackend::ChatCompletions,
            Boundary::VLLenient,
            false,
        ),
        (
            "gemini-3.8-flash",
            ApiBackend::ChatCompletions,
            Boundary::VLLenient,
            false,
        ),
    ] {
        let route = TargetRoute::new(
            backend,
            boundary,
            SearchAdmission::for_row(false, &[] as &[ToolSpec]),
        );
        let projected = project_switch_history(&response.items, model, boundary, None, &route);
        let archives = projected
            .items
            .iter()
            .filter(|item| matches!(item, ConversationItem::BackendToolCall(_)))
            .count();
        assert_eq!(archives, usize::from(retained), "target {model}");
        assert!(projected.items.iter().any(|item| matches!(
            item, ConversationItem::Assistant(assistant)
                if &*assistant.content == "Computing. Doubling. 42"
        )));
        if retained {
            assert!(projected.drops.is_empty());
            let mut replay = response.clone();
            replay.items = projected.items;
            assert_eq!(replay_native_parts(&replay, model), original);
        } else {
            assert_eq!(projected.drops.len(), 1);
            assert_eq!(
                projected.drops[0].reason.as_str(),
                "foreign_gemini_code_execution"
            );
            let repeated = project_switch_history(&projected.items, model, boundary, None, &route);
            assert!(repeated.drops.is_empty());
        }
    }
    assert!(
        replay_native_parts(response, "gemini-4-argon")
            .iter()
            .all(|part| part.executable_code.is_none() && part.code_execution_result.is_none())
    );
}

#[tokio::test]
async fn native_code_execution_keeps_client_call_pairing_and_orphan_cleanup() {
    let mut original = native_code_parts();
    original.push(
        Part::function_call(FunctionCall {
            id: Some("client_1".into()),
            name: "lookup".into(),
            args: Some(serde_json::json!({"n": 42})),
        })
        .with_thought_signature("SIG_CLIENT"),
    );
    let events = run_for_model(
        vec![chunk(original.clone(), Some(FinishReason::Stop))],
        "gemini-3.8-flash",
    )
    .await;
    let response = completed(&events);
    assert_eq!(response.stop_reason, Some(StopReason::ToolCalls));
    let mut items = vec![ConversationItem::user("compute")];
    items.extend(response.items.clone());
    items.push(ConversationItem::tool_result("client_1", "found"));
    let request = xai_grok_sampling_types::ConversationRequest::from_items(items)
        .with_model("gemini-3.8-flash");
    let body = xai_grok_sampling_types::conversation::build_generate_content_request(&request);
    assert_eq!(body.contents[1].parts, original);
    assert_eq!(
        body.contents[2].parts[0]
            .function_response
            .as_ref()
            .unwrap()
            .id
            .as_deref(),
        Some("client_1")
    );
    original.pop();
    assert_eq!(replay_native_parts(response, "gemini-3.8-flash"), original);
}
