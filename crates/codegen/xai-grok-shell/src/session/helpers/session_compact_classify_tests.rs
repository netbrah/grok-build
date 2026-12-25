use super::*;

fn is_det(failure: &CompactFailure) -> bool {
    matches!(failure, CompactFailure::Deterministic(_))
}

fn is_overflow(failure: &CompactFailure) -> bool {
    matches!(failure, CompactFailure::Overflow(_))
}

fn api_error(status: StatusCode, message: &str) -> SamplingError {
    SamplingError::Api {
        status,
        message: message.into(),
        model_metadata: None,
        retry_after_secs: None,
        should_retry: None,
        error_code: None,
    }
}

// The Responses stream parser carries even numeric codes in a stream error.
fn classify_response_event_error(code: Option<&str>, message: &str) -> CompactFailure {
    classify_sampling_error(SamplingError::StreamError {
        error_type: "response.error".to_owned(),
        message: message.to_owned(),
        code: code.map(xai_grok_sampling_types::ApiErrorCode::parse),
    })
}

#[test]
fn sampling_api_4xx_is_deterministic_except_408_and_429() {
    let det = |s: StatusCode| is_det(&classify_sampling_error(api_error(s, "test")));
    assert!(det(StatusCode::BAD_REQUEST));
    assert!(det(StatusCode::UNAUTHORIZED));
    assert!(det(StatusCode::FORBIDDEN));
    assert!(det(StatusCode::NOT_FOUND));
    assert!(!det(StatusCode::REQUEST_TIMEOUT));
    assert!(!det(StatusCode::TOO_MANY_REQUESTS));
    assert!(!det(StatusCode::INTERNAL_SERVER_ERROR));
    assert!(!det(StatusCode::BAD_GATEWAY));
    assert!(!det(StatusCode::SERVICE_UNAVAILABLE));
}

#[test]
fn sampling_timeout_and_throttling_honor_retry_veto() {
    for status in [StatusCode::REQUEST_TIMEOUT, StatusCode::TOO_MANY_REQUESTS] {
        assert!(matches!(
            classify_sampling_error(api_error(status, "timed out")),
            CompactFailure::Transient(_)
        ));
        let mut vetoed = api_error(status, "timed out");
        if let SamplingError::Api { should_retry, .. } = &mut vetoed {
            *should_retry = Some(false);
        }
        assert!(is_det(&classify_sampling_error(vetoed)));
    }
}

#[test]
fn sampling_api_413_is_overflow_by_status_alone() {
    assert!(is_overflow(&classify_sampling_error(api_error(
        StatusCode::PAYLOAD_TOO_LARGE,
        "Request failed (HTTP 413)."
    ))));
}

#[test]
fn sampling_api_drifted_size_wordings_are_overflow() {
    // Fleet-observed size-overflow wordings.
    for msg in [
        "exceed_context_size_error: request (300000 tokens) exceeds the model context size",
        "payload_too_large: Chat history exceeds the 800-message limit",
        "Input length (300000 tokens) exceeds the maximum allowed length (200000 tokens)",
    ] {
        assert!(
            is_overflow(&classify_sampling_error(api_error(
                StatusCode::BAD_REQUEST,
                msg
            ))),
            "should be overflow: {msg}"
        );
    }
    // A generic 400 stays plain Deterministic — no ladder.
    assert!(is_det(&classify_sampling_error(api_error(
        StatusCode::BAD_REQUEST,
        "invalid tool schema"
    ))));
}

#[test]
fn sampling_tpm_429_with_retry_after_stays_transient() {
    // A TPM 429 with Retry-After and size wording: the server is promising
    // capacity later, so the compaction loop backs off instead of burning an
    // input-ladder stage (see SamplingError::is_context_length_error).
    let size_text = "Request too large for model: Limit 30000, Requested 50000 tokens per min";
    let mut with_retry_after = api_error(StatusCode::TOO_MANY_REQUESTS, size_text);
    if let SamplingError::Api {
        retry_after_secs, ..
    } = &mut with_retry_after
    {
        *retry_after_secs = Some(7);
    }
    assert!(matches!(
        classify_sampling_error(with_retry_after),
        CompactFailure::Transient(_)
    ));
    // Without Retry-After the same wording is a per-request cap — Overflow.
    assert!(is_overflow(&classify_sampling_error(api_error(
        StatusCode::TOO_MANY_REQUESTS,
        size_text
    ))));
}

#[test]
fn sampling_stream_error_with_size_message_is_overflow() {
    // The fleet shape "stream error (BAD_REQUEST): Input length (N tokens)
    // exceeds the maximum allowed length (M tokens)".
    assert!(is_overflow(&classify_sampling_error(
        SamplingError::StreamError {
            error_type: "BAD_REQUEST".into(),
            message: "Input length (300000 tokens) exceeds the maximum allowed length \
                      (200000 tokens)"
                .into(),
            code: None,
        }
    )));
}

#[test]
fn sampling_stream_error_with_structured_size_code_is_overflow() {
    // Opaque message: the structured code slot is the only signal.
    for code in ["413", "payload_too_large", "request_too_large"] {
        assert!(
            is_overflow(&classify_sampling_error(SamplingError::StreamError {
                error_type: "BAD_REQUEST".into(),
                message: "request rejected".into(),
                code: Some(xai_grok_sampling_types::ApiErrorCode::parse(code)),
            })),
            "should be overflow for code: {code}"
        );
    }
    // An opaque stream error with a non-size code stays transient.
    assert!(!is_det(&classify_sampling_error(
        SamplingError::StreamError {
            error_type: "server_error".into(),
            message: "internal error".into(),
            code: Some(xai_grok_sampling_types::ApiErrorCode::parse(
                "overloaded_error"
            )),
        }
    )));
}

#[test]
fn sampling_deterministic_in_stream_error_is_deterministic_not_transient() {
    // C3 wire shape: LiteLLM opaque in-stream failure with no structured code.
    // `Transient` here would be retried by the compaction engine (3-attempt
    // storm); `Deterministic` short-circuits the pass on attempt 1.
    assert!(is_det(&classify_sampling_error(
        SamplingError::StreamError {
            error_type: "unknown".into(),
            message: "litellm.APIError: Response API in-stream error".into(),
            code: None,
        }
    )));
    // Over-capacity in-stream text is the same class.
    assert!(is_det(&classify_sampling_error(
        SamplingError::StreamError {
            error_type: "unknown".into(),
            message: "litellm.APIError: over capacity".into(),
            code: None,
        }
    )));
    // EventStreamError carries the same text set.
    assert!(is_det(&classify_sampling_error(
        SamplingError::EventStreamError("litellm.APIError: Response API in-stream error".into())
    )));
    // Unknown failures stop. A typed overload can retry.
    assert!(is_det(&classify_sampling_error(
        SamplingError::StreamError {
            error_type: "unknown".into(),
            message: "stream interrupted".into(),
            code: None,
        }
    )));
    assert!(!is_det(&classify_sampling_error(
        SamplingError::StreamError {
            error_type: "overloaded_error".into(),
            message: "The server is overloaded.".into(),
            code: None,
        }
    )));
}

#[test]
fn response_event_deterministic_in_stream_text_is_deterministic() {
    // Codeless opaque in-stream text on the Responses-wire error events: the
    // same deterministic class as SamplingError::StreamError above.
    assert!(is_det(&classify_response_event_error(
        None,
        "litellm.APIError: Response API in-stream error"
    )));
    assert!(is_det(&classify_response_event_error(
        Some("error"),
        "over capacity"
    )));
    // Structured signals keep priority: 408/429 stay transient whatever the text.
    assert!(!is_det(&classify_response_event_error(
        Some("429"),
        "over capacity"
    )));
    assert!(!is_det(&classify_response_event_error(
        Some("408"),
        "over capacity"
    )));
    assert!(is_det(&classify_response_event_error(
        None,
        "stream interrupted"
    )));
}

#[test]
fn sampling_non_api_variants_classify_correctly() {
    assert!(is_det(&classify_sampling_error(
        SamplingError::auth_unknown("expired")
    )));
    assert!(is_det(&classify_sampling_error(
        SamplingError::InvalidConfiguration("missing key")
    )));
    assert!(!is_det(&classify_sampling_error(
        SamplingError::IdleTimeout { elapsed_secs: 60 }
    )));
    assert!(!is_det(&classify_sampling_error(
        SamplingError::EventStreamError("connection reset".into())
    )));
    assert!(!is_det(&classify_sampling_error(
        SamplingError::StreamError {
            error_type: "overloaded_error".into(),
            message: "try again".into(),
            code: None,
        }
    )));
}

#[test]
fn response_event_invalid_request_error_marker_is_deterministic() {
    // The documented schema-violation marker for the Anthropic Messages API
    // Production `messages.X.content.Y: thinking blocks ...` errors take this branch
    assert!(is_det(&classify_response_event_error(
        Some("invalid_request_error"),
        "messages.27.content.1: ..."
    )));
    // The marker can also appear in the message body (e.g. wrapped error envelopes from gateways).
    assert!(is_det(&classify_response_event_error(
        Some("400"),
        "Provider returned invalid_request_error: messages.X..."
    )));
}

#[test]
fn response_event_numeric_codes_match_http_classification() {
    let det = |c: &str| is_det(&classify_response_event_error(Some(c), "msg"));
    assert!(det("400"));
    assert!(det("401"));
    assert!(det("403"));
    assert!(det("404"));
    assert!(!det("408"));
    assert!(!det("429"));
    assert!(!det("500"));
    assert!(!det("503"));
}

#[test]
fn response_event_invalid_request_marker_with_size_text_is_overflow() {
    // Real overflows arrive AS invalid_request_error with size text — pins
    // that size outranks the schema marker.
    assert!(is_overflow(&classify_response_event_error(
        Some("invalid_request_error"),
        "prompt is too long: 300000 tokens > 200000 maximum"
    )));
}

#[test]
fn response_event_size_codes_are_overflow() {
    for code in ["413", "payload_too_large", "request_too_large"] {
        assert!(
            is_overflow(&classify_response_event_error(Some(code), "msg")),
            "should be overflow for code: {code}"
        );
    }
}

#[test]
fn response_event_unknown_code_is_terminal() {
    assert!(is_det(&classify_response_event_error(None, "msg")));
    assert!(is_det(&classify_response_event_error(Some("error"), "msg")));
    assert!(!is_det(&classify_response_event_error(
        Some("overloaded_error"),
        "msg"
    )));
}

#[test]
fn response_event_marker_in_message_with_no_code_is_deterministic() {
    // The most permissive shape an Anthropic Messages API might emit
    assert!(is_det(&classify_response_event_error(
        None,
        "messages.X.content.Y: invalid_request_error: ..."
    )));
}

#[test]
fn response_event_context_length_message_is_overflow() {
    // The inference backend streams the size overflow as a ResponseError with no usable code (`code="none"`); only the message identifies it
    assert!(is_overflow(&classify_response_event_error(
        None,
        "The prompt is too long for this model's context window."
    )));
}

#[test]
fn sampling_api_500_with_context_length_message_is_overflow() {
    // The sampler synthesizes status=500 from a streamed size overflow, so
    // status alone reads transient; the message must still short-circuit.
    assert!(is_overflow(&classify_sampling_error(api_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "API error (status 500 Internal Server Error): \
         The prompt is too long for this model's context window."
    ))));
}

#[test]
fn sampling_http_is_transient() {
    // reqwest::Error has no public constructor; trigger one via a known-bad request
    // reqwest's TCP connect needs a Tokio reactor; futures::executor is not enough (CI runs in a Bazel sandbox where the failure surfaces)
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let http_err = rt
        .block_on(reqwest::get("http://127.0.0.1:0"))
        .expect_err("connecting to port 0 must fail");
    assert!(!is_det(&classify_sampling_error(SamplingError::Http(
        http_err
    ))));
}

#[test]
fn sampling_serialization_is_deterministic() {
    let serde_err = serde_json::from_str::<u32>("not a number").unwrap_err();
    assert!(is_det(&classify_sampling_error(
        SamplingError::Serialization(serde_err)
    )));
}

#[test]
fn classifier_preserves_acp_error_data() {
    let CompactFailure::Deterministic(err) = classify_sampling_error(SamplingError::Api {
        status: StatusCode::BAD_REQUEST,
        message: "bad payload".into(),
        model_metadata: None,
        retry_after_secs: None,
        should_retry: None,
        error_code: None,
    }) else {
        panic!("expected Deterministic for 400");
    };
    let data = err.data.as_ref().and_then(|d| d.as_str()).unwrap();
    assert!(data.contains("compact failed"));
    assert!(data.contains("bad payload"));

    let CompactFailure::Transient(err) = classify_sampling_error(SamplingError::Api {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: "upstream blip".into(),
        model_metadata: None,
        retry_after_secs: None,
        should_retry: None,
        error_code: None,
    }) else {
        panic!("expected Transient for 500");
    };
    let data = err.data.as_ref().and_then(|d| d.as_str()).unwrap();
    assert!(data.contains("upstream blip"));

    let CompactFailure::Overflow(err) = classify_sampling_error(api_error(
        StatusCode::PAYLOAD_TOO_LARGE,
        "Request failed (HTTP 413).",
    )) else {
        panic!("expected Overflow for 413");
    };
    let data = err.data.as_ref().and_then(|d| d.as_str()).unwrap();
    assert!(data.contains("compact failed"));
    assert!(data.contains("Request failed (HTTP 413)."));
}

fn summary_response(text: &str, stop_reason: Option<StopReason>) -> ConversationResponse {
    ConversationResponse {
        items: vec![ConversationItem::assistant(text.to_owned())],
        stop_reason,
        usage: None,
        cost_usd_ticks: None,
        message_chunks_emitted: 0,
        doom_loop_signals: Vec::new(),
        stop_message: None,
        message_id: None,
        raw_stop_reason: None,
        stop_sequence: None,
    }
}

#[test]
fn compact_refusal_precedes_empty_partial_and_size_recovery() {
    for text in ["", "<summary>partial"] {
        assert!(matches!(
            compact_output(
                summary_response(text, Some(StopReason::ContentFilter)),
                Default::default()
            ),
            Err(CompactFailure::Refusal)
        ));
        assert!(matches!(
            compact_output(summary_response(text, None), Default::default()),
            Err(CompactFailure::Deterministic(_))
        ));
    }
    assert!(matches!(
        classify_response_event_error(Some("content_filter"), "prompt is too long"),
        CompactFailure::Refusal
    ));
    assert!(matches!(
        classify_sampling_error(SamplingError::IdleTimeout { elapsed_secs: 10 }),
        CompactFailure::Transient(_)
    ));
}

#[test]
fn compact_output_retains_stream_timing() {
    let output = compact_output(
        summary_response("summary", Some(StopReason::Stop)),
        xai_grok_sampler::InferenceLatencyStats {
            time_to_first_token_ms: Some(7),
            time_to_last_byte_ms: 20,
            chunk_count: 2,
            itl_max_ms: Some(13),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(output.model_wait_ms(), Some(20));
    assert_eq!(output.ttft_ms, Some(7));
    assert_eq!(output.delta_count, 2);
    assert_eq!(output.itl_max_ms, Some(13));
}

#[test]
fn compaction_outcome_as_str_is_stable() {
    assert_eq!(CompactionOutcome::Success.as_ref(), "success");
    assert_eq!(CompactionOutcome::Truncated.as_ref(), "truncated");
    assert_eq!(CompactionOutcome::Deterministic.as_ref(), "deterministic");
    assert_eq!(CompactionOutcome::Transient.as_ref(), "transient");
    assert_eq!(CompactionOutcome::Degenerate.as_ref(), "degenerate");
    assert_eq!(CompactionOutcome::Failed.as_ref(), "failed");
}

// ------------------------------------------------------------------
// REQVALID-1 47a-fix (m-1, ruling R-2): the local pre-HTTP SIZE-FAMILY
// RequestValidation violations (N1 message count, N2 encoded-body cap) are
// ladder-recoverable — shrinking the compaction input shrinks the offending
// request. The other variants stay Deterministic.
// ------------------------------------------------------------------

#[test]
fn request_validation_too_many_messages_is_overflow() {
    let failure = classify_sampling_error(SamplingError::RequestValidation(
        xai_grok_sampling_types::request_validation::RequestValidationError::TooManyMessages {
            count: 100_001,
        },
    ));
    assert!(
        is_overflow(&failure),
        "N1 (too many messages) is size-family: the compaction input ladder must engage (R-2)"
    );
    assert!(!is_det(&failure));
}

#[test]
fn request_validation_encoded_body_too_large_is_overflow() {
    let failure = classify_sampling_error(SamplingError::RequestValidation(
        xai_grok_sampling_types::request_validation::RequestValidationError::EncodedBodyTooLarge {
            bytes: 32_000_001,
        },
    ));
    assert!(
        is_overflow(&failure),
        "N2 (encoded body too large) is size-family: the compaction input ladder must engage (R-2)"
    );
    assert!(!is_det(&failure));
}

#[test]
fn request_validation_counter_overflow_stays_deterministic() {
    let failure = classify_sampling_error(SamplingError::RequestValidation(
        xai_grok_sampling_types::request_validation::RequestValidationError::CounterOverflow,
    ));
    assert!(is_det(&failure));
}

// ------------------------------------------------------------------
// REQVALID-1 47b, T24b: the 9 V1 invariant variants stay
// `Deterministic` in the compact classifier. The R-2 carve-out above
// covers only TooManyMessages | EncodedBodyTooLarge (the size-family
// pair); the deterministic arm catches every other V1 variant —
// shrinking the compaction input cannot fix a role-order / pairing /
// mutual-exclusion / budget / cache-marker / stream invariant. GREEN in
// RED-2 by construction: the variants exist since RED-1 and
// `classify_sampling_error` is unchanged, so this records honestly.
// ------------------------------------------------------------------

#[test]
fn v1_variants_compact_classify_deterministic() {
    use xai_grok_sampling_types::messages::MessageRole;
    use xai_grok_sampling_types::request_validation::RequestValidationError;
    let variants = [
        RequestValidationError::MissingRequiredField { field: "model" },
        RequestValidationError::InvalidRoleOrder {
            index: 0,
            role: MessageRole::Assistant,
        },
        RequestValidationError::UnpairedToolResult {
            id: "toolu_47b".into(),
        },
        RequestValidationError::UnansweredToolUse {
            id: "toolu_47b".into(),
        },
        RequestValidationError::MutuallyExclusiveFields {
            a: "thinking",
            b: "top_k",
        },
        RequestValidationError::ThinkingBudgetExceedsMaxTokens {
            budget: 1,
            max_tokens: 0,
        },
        RequestValidationError::CacheMarkerCountExceeded { count: 5 },
        RequestValidationError::CacheMarkerMisplaced { at: 0 },
        RequestValidationError::StreamFieldInvalid { value: false },
    ];
    for variant in variants {
        let description = format!("{variant:?}");
        let failure = classify_sampling_error(SamplingError::RequestValidation(variant));
        assert!(
            is_det(&failure),
            "V1 invariant violations are client-side deterministic (the R-2 carve-out excludes them), got: {failure:?} for {description}"
        );
    }
}
