use std::time::Duration;

use xai_grok_sampling_types::{SamplingError, is_retryable_api_status};

pub const RATE_LIMIT_RETRY_THRESHOLD: u32 = 2;

pub const RATE_LIMIT_RETRY_DISABLED: u32 = 1;

pub const DEFAULT_MAX_RETRIES: u32 = 15;

pub const MAX_RETRY_BACKOFF: Duration = Duration::from_secs(30);

pub const TRANSPORT_REBUILD_BACKOFF: Duration = Duration::from_millis(200);

pub(crate) fn resolve_max_retries_with_env(
    env_override: Option<&str>,
    model_max_retries: Option<u32>,
) -> u32 {
    env_override
        .and_then(|value| value.parse::<u32>().ok())
        .or(model_max_retries)
        .unwrap_or(DEFAULT_MAX_RETRIES)
}

pub fn resolve_max_retries(model_max_retries: Option<u32>) -> u32 {
    let env_override = std::env::var("GROK_MAX_RETRIES").ok();
    resolve_max_retries_with_env(env_override.as_deref(), model_max_retries)
}

pub fn doom_loop_backoff(retry_count: u32) -> Duration {
    use std::hash::{Hash, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};

    static JITTER_SEQ: AtomicU64 = AtomicU64::new(0);

    let mut hasher = std::hash::DefaultHasher::new();
    JITTER_SEQ.fetch_add(1, Ordering::Relaxed).hash(&mut hasher);
    retry_count.hash(&mut hasher);
    Duration::from_millis(hasher.finish() % 251)
}

pub fn retry_backoff_with_jitter(retry_count: u32) -> Duration {
    let shift = retry_count.saturating_sub(1);
    let base_ms = 2000u64
        .checked_shl(shift)
        .unwrap_or(u64::MAX)
        .min(MAX_RETRY_BACKOFF.as_millis() as u64);
    jitter_backoff(Duration::from_millis(base_ms))
}

pub fn jitter_backoff(base: Duration) -> Duration {
    use std::hash::{Hash, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};

    static JITTER_SEQ: AtomicU64 = AtomicU64::new(0);

    let base_ms = base.as_millis() as u64;
    let jitter_range = base_ms / 5;
    let mut hasher = std::hash::DefaultHasher::new();
    JITTER_SEQ.fetch_add(1, Ordering::Relaxed).hash(&mut hasher);
    std::thread::current().id().hash(&mut hasher);
    let jitter = hasher.finish() % (jitter_range * 2 + 1);
    Duration::from_millis(base_ms - jitter_range + jitter)
}

pub fn retry_after_or_backoff(attempt: u32, retry_after_secs: Option<u64>) -> Duration {
    match retry_after_secs.filter(|secs| *secs > 0) {
        Some(secs) => jitter_backoff(Duration::from_secs(secs).min(MAX_RETRY_BACKOFF)),
        None => retry_backoff_with_jitter(attempt),
    }
}

#[derive(Debug)]
pub enum RetryDecision {
    Retry {
        backoff: Duration,
    },

    RetryWithBackoff {
        backoff: Duration,
        is_rate_limited: bool,
    },

    RetryWithImageStrip,

    RetryWithClientRebuild {
        backoff: Duration,
    },

    /// Provenance: hyper-grok-build@45e984f3 packages/ai/xai-grok-sampler/src/retry.rs:187 :: classify_error model-bound arm (adapted; HY placement before the max_retries gate — ledger §CROSSWIRE-1)
    /// The provider rejected model-bound continuation state (stale
    /// reasoning / thinking signatures / item ids / encrypted content). Strip
    /// it and retry ONCE with the portable transcript; the request task fails
    /// closed when there is nothing left to strip. Not gated by the transport
    /// retry budget (classified before the `max_retries == 0` fatal gate).
    RetryWithModelBoundStateStrip,

    /// XW-ENC-AFFINITY-1 (apex-mf6): the surgical SIG-ENC-BOUNDARY arm —
    /// the request's OWN ciphertext is boundary-incompatible (503
    /// encryption-boundary phrasing / 400 invalid_encrypted_content).
    /// BULK-STRIP every reasoning item's `encrypted_content` (carriers
    /// excluded — retain-only) and retry once; the request task fails
    /// closed (no-loop guard) when there is nothing left to strip.
    /// PAYLOAD-ONLY: no store write, no ModelBoundStateStripped event.
    /// HY placement: classified before the `max_retries == 0` fatal gate
    /// (a boundary mismatch is recoverable at zero transport budget).
    StripEncryptedAndRetry,

    EmitToSession(SamplingError),

    Fatal(SamplingError),
}

pub fn classify_error(
    err: &SamplingError,
    retry_count: u32,
    max_retries: u32,
    rate_limit_threshold: u32,
) -> RetryDecision {
    if err.is_auth_error() {
        return RetryDecision::EmitToSession(clone_error(err));
    }
    // XW-ENC-AFFINITY-1 (apex-mf6): the SIG-ENC-BOUNDARY class is a strict
    // subset of family 1 (model-bound) — dispatch it to the SURGICAL arm
    // above the coarse catch-all (D3: a mismatch means the REQUEST's
    // routing is wrong, so the payload's reasoning ciphertext is stripped
    // field-level and the store keeps ciphertext + mint_tag for
    // re-pinning). HY placement: before the max_retries==0 fatal gate,
    // mirror of the model-bound arm below.
    if err.is_enc_boundary_error() {
        return RetryDecision::StripEncryptedAndRetry;
    }
    // Opaque history is optional continuation state. When the provider rejects
    // it, strip the model-bound state and retry the portable transcript once
    // instead of forcing a new session after a model switch. The request task
    // fails closed when there is nothing to strip. Deliberately placed BEFORE
    // the `max_retries == 0` fatal gate (HY placement): a model-switch
    // rejection is recoverable even when the transport retry budget is zero.
    // This supersedes the legacy `is_encrypted_content_error -> EmitToSession`
    // arm: encrypted content is one family of the model-bound class, and the
    // sanitized transcript (post-strip) is portable and recoverable.
    if err.is_model_bound_history_error() {
        return RetryDecision::RetryWithModelBoundStateStrip;
    }
    if max_retries == 0 {
        return RetryDecision::Fatal(clone_error(err));
    }

    // Token overflows fail fast via the retry veto below; byte-coded rejections (413 or a byte-size code) strip images and retry
    if err.is_payload_too_large() || err.is_byte_size_overflow_coded() {
        return RetryDecision::RetryWithImageStrip;
    }

    if err.is_image_processing_error() {
        return RetryDecision::RetryWithImageStrip;
    }

    if err.is_retry_vetoed() {
        return RetryDecision::Fatal(clone_error(err));
    }

    // Deterministic in-stream errors (opaque proxy failures / over-capacity):
    // re-sending cannot help; fail fast instead of burning the retry budget
    // (C3: a 3-attempt compaction storm on a single upstream failure)
    if err.is_deterministic_in_stream_error() {
        return RetryDecision::Fatal(clone_error(err));
    }

    if matches!(err, SamplingError::DoomLoopDetected { .. }) {
        return RetryDecision::Retry {
            backoff: doom_loop_backoff(retry_count + 1),
        };
    }

    if err.is_rate_limited() {
        let next_attempt = retry_count + 1;
        if next_attempt >= max_retries.min(rate_limit_threshold) {
            return RetryDecision::Fatal(clone_error(err));
        }
        let backoff = err
            .retry_after()
            .map(Duration::from_secs)
            .unwrap_or_else(|| retry_backoff_with_jitter(next_attempt));
        return RetryDecision::RetryWithBackoff {
            backoff,
            is_rate_limited: true,
        };
    }

    if err.is_retryable() {
        let next_attempt = retry_count + 1;
        if next_attempt >= max_retries {
            return RetryDecision::Fatal(clone_error(err));
        }
        if next_attempt == 1 {
            let backoff = match err {
                SamplingError::Http(_) => jitter_backoff(TRANSPORT_REBUILD_BACKOFF),
                _ => retry_after_or_backoff(next_attempt, err.retry_after()),
            };
            return RetryDecision::RetryWithClientRebuild { backoff };
        }
        return RetryDecision::Retry {
            backoff: retry_after_or_backoff(next_attempt, err.retry_after()),
        };
    }

    RetryDecision::Fatal(clone_error(err))
}

pub fn format_sampling_error(err: &SamplingError, retry_count: Option<u32>) -> String {
    let retry_prefix = match retry_count {
        Some(count) => format!("Request failed after {} retries. ", count),
        None => String::new(),
    };

    match err {
        SamplingError::Auth { message, .. } => {
            format!(
                "{}Authentication failed: {}. Please check your API key configuration.",
                retry_prefix, message
            )
        }
        SamplingError::InvalidConfiguration(msg) => {
            format!(
                "{}Invalid configuration: {}. Please check your model settings.",
                retry_prefix, msg
            )
        }
        SamplingError::MtlsConfiguration(msg) => {
            format!(
                "{}Invalid mTLS configuration: {}. Please check the model endpoint and certificate directory.",
                retry_prefix, msg
            )
        }

        SamplingError::Http(e) => {
            let mut details = Vec::new();
            if e.is_timeout() {
                details.push("timeout".to_string());
            }
            if e.is_connect() {
                details.push("connection failed".to_string());
            }
            if let Some(status) = e.status() {
                details.push(format!("status {}", status));
            }
            if let Some(url) = e.url() {
                details.push(format!("url: {}", url));
            }
            let detail_str = if details.is_empty() {
                e.to_string()
            } else {
                format!("{} ({})", e, details.join(", "))
            };
            format!(
                "{}HTTP request failed: {}. This may be a network issue or the API endpoint may be unavailable.",
                retry_prefix, detail_str
            )
        }
        SamplingError::Serialization(e) => {
            format!(
                "{}Failed to parse API response at line {} column {}: {}. This indicates an unexpected response format from the server.",
                retry_prefix,
                e.line(),
                e.column(),
                e
            )
        }
        SamplingError::Api {
            status, message, ..
        } => {
            let status_hint = match status.as_u16() {
                400 => " (bad request - check your input)",
                401 | 403 => " (authentication issue - check your API key)",
                404 => " (endpoint not found - check model configuration)",
                413 => " (request too large - try /compact or start new session)",
                429 => " (rate limited - please wait and retry)",
                500 => " (server internal error)",
                _ if is_retryable_api_status(*status) => " (server unavailable - please retry)",
                _ => "",
            };
            format!(
                "{}API error (HTTP {}{}): {}",
                retry_prefix,
                status.as_u16(),
                status_hint,
                message
            )
        }
        SamplingError::EventStreamError(msg) => {
            format!(
                "{}Event stream error: {}. The connection to the server was interrupted.",
                retry_prefix, msg
            )
        }
        SamplingError::StreamError {
            error_type,
            message,
            ..
        } => {
            format!(
                "{}Server stream error ({}): {}. The server encountered an error while streaming the response.",
                retry_prefix, error_type, message
            )
        }
        SamplingError::IdleTimeout { elapsed_secs } => {
            format!(
                "{}Model stopped responding after {}s. The model may be overloaded or stuck. Try again or use a different model.",
                retry_prefix, elapsed_secs
            )
        }
        SamplingError::EmptyResponse { context } => {
            format!(
                "{}Empty response from model ({}): model={}, had_reasoning={}, finish_reason={}, completion_tokens={}",
                retry_prefix,
                context.reason,
                context.model,
                context.had_reasoning,
                context.finish_reason_str(),
                context.completion_tokens.unwrap_or(0),
            )
        }
        SamplingError::MaxTokensTruncation => {
            format!("{}Response truncated by max_tokens.", retry_prefix)
        }
        SamplingError::DoomLoopDetected { triggers, .. } => {
            format!(
                "{}Server detected a reasoning loop ({}); resampling the response.",
                retry_prefix,
                triggers.join(", ")
            )
        }
        SamplingError::RequestValidation(e) => {
            format!("{}Request validation failed: {e}", retry_prefix)
        }
        SamplingError::IncompleteTurn { .. } => format!("{retry_prefix}{err}"),
        // Unsupported stop control (pause_turn) is a terminal error — it is never retried, so
        // this notice arm is defensive (exhaustiveness); the message names the control.
        SamplingError::UnsupportedStopControl { wire_reason } => {
            format!(
                "{}The model requested the unsupported control `{wire_reason}`; the turn was not committed.",
                retry_prefix
            )
        }
    }
}

pub(crate) fn clone_error(err: &SamplingError) -> SamplingError {
    match err {
        SamplingError::Auth {
            message,
            credential,
        } => SamplingError::Auth {
            message: message.clone(),
            credential: *credential,
        },
        SamplingError::InvalidConfiguration(msg) => SamplingError::InvalidConfiguration(msg),
        SamplingError::MtlsConfiguration(msg) => SamplingError::MtlsConfiguration(msg.clone()),
        SamplingError::Http(e) => SamplingError::EventStreamError(e.to_string()),
        SamplingError::Serialization(e) => SamplingError::serialization_message(e),
        SamplingError::Api {
            status,
            message,
            model_metadata,
            retry_after_secs,
            should_retry,
            error_code,
        } => SamplingError::Api {
            status: *status,
            message: message.clone(),
            model_metadata: model_metadata.clone(),
            retry_after_secs: *retry_after_secs,
            should_retry: *should_retry,
            error_code: error_code.clone(),
        },
        SamplingError::EventStreamError(msg) => SamplingError::EventStreamError(msg.clone()),
        SamplingError::StreamError {
            error_type,
            message,
            code,
        } => SamplingError::StreamError {
            error_type: error_type.clone(),
            message: message.clone(),
            code: code.clone(),
        },
        SamplingError::IdleTimeout { elapsed_secs } => SamplingError::IdleTimeout {
            elapsed_secs: *elapsed_secs,
        },
        SamplingError::EmptyResponse { context } => SamplingError::EmptyResponse {
            context: context.clone(),
        },
        SamplingError::MaxTokensTruncation => SamplingError::MaxTokensTruncation,
        SamplingError::DoomLoopDetected {
            triggers,
            aborted_at_chunk,
        } => SamplingError::DoomLoopDetected {
            triggers: triggers.clone(),
            aborted_at_chunk: *aborted_at_chunk,
        },
        SamplingError::RequestValidation(e) => SamplingError::RequestValidation(e.clone()),
        SamplingError::IncompleteTurn { cause } => SamplingError::IncompleteTurn {
            cause: cause.clone(),
        },
        SamplingError::UnsupportedStopControl { wire_reason } => {
            SamplingError::UnsupportedStopControl {
                wire_reason: wire_reason.clone(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::StatusCode;
    use xai_grok_sampling_types::ApiErrorCode;

    fn api_err(status: StatusCode, message: &str) -> SamplingError {
        SamplingError::Api {
            status,
            message: message.to_string(),
            model_metadata: None,
            retry_after_secs: None,
            should_retry: None,
            error_code: None,
        }
    }

    fn api_err_with_retry_after(status: StatusCode, retry_after: u64) -> SamplingError {
        SamplingError::Api {
            status,
            message: "x".to_string(),
            model_metadata: None,
            retry_after_secs: Some(retry_after),
            should_retry: None,
            error_code: None,
        }
    }

    #[test]
    fn resolve_max_retries_env_override_takes_precedence() {
        assert_eq!(resolve_max_retries_with_env(Some("9"), Some(3)), 9);
    }

    #[test]
    fn resolve_max_retries_falls_back_to_model() {
        assert_eq!(resolve_max_retries_with_env(None, Some(7)), 7);
    }

    #[test]
    fn resolve_max_retries_default() {
        assert_eq!(
            resolve_max_retries_with_env(None, None),
            DEFAULT_MAX_RETRIES
        );
    }

    #[test]
    fn resolve_max_retries_invalid_env_falls_through() {
        assert_eq!(resolve_max_retries_with_env(Some("abc"), Some(4)), 4);
    }

    #[test]
    fn backoff_first_retry_is_around_two_seconds() {
        let backoff = retry_backoff_with_jitter(1);
        assert!(
            backoff >= Duration::from_millis(1600) && backoff <= Duration::from_millis(2400),
            "first retry backoff out of range: {:?}",
            backoff
        );
    }

    #[test]
    fn backoff_doubles_then_caps_at_thirty_seconds() {
        let r2 = retry_backoff_with_jitter(2);
        assert!(r2 >= Duration::from_millis(3200) && r2 <= Duration::from_millis(4800));

        let r10 = retry_backoff_with_jitter(10);
        assert!(r10 >= Duration::from_millis(24_000) && r10 <= Duration::from_millis(36_000));
    }

    #[test]
    fn backoff_zero_retry_count_is_well_defined() {
        let backoff = retry_backoff_with_jitter(0);
        assert!(backoff >= Duration::from_millis(1600) && backoff <= Duration::from_millis(2400));
    }

    #[test]
    fn classify_auth_error_emits_to_session() {
        let err = SamplingError::auth_unknown("bad token");
        match classify_error(&err, 0, 5, RATE_LIMIT_RETRY_THRESHOLD) {
            RetryDecision::EmitToSession(SamplingError::Auth { .. }) => {}
            other => panic!("expected EmitToSession(Auth), got {other:?}"),
        }
    }

    #[test]
    fn classify_unauthorized_emits_to_session() {
        let err = api_err(StatusCode::UNAUTHORIZED, "no");
        match classify_error(&err, 0, 5, RATE_LIMIT_RETRY_THRESHOLD) {
            RetryDecision::EmitToSession(SamplingError::Api { status, .. }) => {
                assert_eq!(status, StatusCode::UNAUTHORIZED);
            }
            other => panic!("expected EmitToSession(Api 401), got {other:?}"),
        }
    }

    #[test]
    fn classify_model_bound_history_strips_state() {
        // Sanctioned upgrade: an encrypted-content 400 was terminal
        // (EmitToSession); it now routes to the reactive strip + one retry,
        // because the stripped transcript is portable and recoverable.
        let err = api_err(
            StatusCode::BAD_REQUEST,
            "Could not decrypt the provided encrypted_content",
        );
        assert!(
            matches!(
                classify_error(&err, 0, 5, RATE_LIMIT_RETRY_THRESHOLD),
                RetryDecision::RetryWithModelBoundStateStrip
            ),
            "encrypted-content 400 must route to the model-bound strip (upgraded from terminal)"
        );
    }

    #[test]
    fn classify_model_bound_azure_content_rejection_strips_state() {
        // The exact XREPLAY-1 shape: a verbatim reasoning item (content+id)
        // rejected under the strict input schema. Must route to the strip so
        // the reactive recovery fires instead of dying as a same-payload retry.
        let err = api_err(
            StatusCode::BAD_REQUEST,
            "Invalid 'input[7].content': array too long. Expected an array with maximum length 0. code: array_above_max_length",
        );
        assert!(matches!(
            classify_error(&err, 0, 5, RATE_LIMIT_RETRY_THRESHOLD),
            RetryDecision::RetryWithModelBoundStateStrip
        ));
    }

    #[test]
    fn classify_model_bound_item_id_not_found_strips_state() {
        // The exact XREPLAY-2 shape: a stale rs_* id replayed onto a
        // store=false endpoint.
        let err = api_err(
            StatusCode::BAD_REQUEST,
            "Item with id 'rs_54ed3f3e8714491c84c6fca38bcbb44a' not found. Items are not persisted when `store` is set to false",
        );
        assert!(matches!(
            classify_error(&err, 0, 5, RATE_LIMIT_RETRY_THRESHOLD),
            RetryDecision::RetryWithModelBoundStateStrip
        ));
    }

    #[test]
    fn classify_model_bound_is_not_gated_by_max_retries() {
        // The model-bound arm sits BEFORE the max_retries==0 fatal gate
        // (HY placement): a model switch rejection is recoverable even when
        // the caller disabled the transport retry budget.
        let err = api_err(
            StatusCode::BAD_REQUEST,
            "Could not decrypt the provided encrypted_content",
        );
        assert!(matches!(
            classify_error(&err, 0, 0, RATE_LIMIT_RETRY_THRESHOLD),
            RetryDecision::RetryWithModelBoundStateStrip
        ));
    }

    #[test]
    fn classify_model_bound_text_on_429_is_not_a_strip() {
        // Status gate: model-bound text on a 429 is a rate-limit (handled by
        // the retry budget), never the reactive strip.
        let err = SamplingError::Api {
            status: StatusCode::TOO_MANY_REQUESTS,
            message: "Item with id 'rs_x' not found".to_string(),
            model_metadata: None,
            retry_after_secs: Some(5),
            should_retry: None,
            error_code: None,
        };
        assert!(!matches!(
            classify_error(&err, 0, 5, RATE_LIMIT_RETRY_THRESHOLD),
            RetryDecision::RetryWithModelBoundStateStrip
        ));
    }

    // np-fix-order-400-retry (apex ruling 15 addendum 8). Verbatim
    // `response.body` from harness-lab@6eecc97 bk_bucketed_opus55.json.
    const ORDER_400_OPEN_LOOP_OPUS_BODY: &str = include_str!(
        "../../xai-grok-sampling-types/testdata/order_400/bk_bucketed_opus55_body.json"
    );

    #[test]
    fn order_400_routes_to_model_bound_strip() {
        let message = xai_grok_sampling_types::user_facing_api_error_message(
            StatusCode::BAD_REQUEST,
            ORDER_400_OPEN_LOOP_OPUS_BODY.as_bytes(),
        );
        let err = api_err(StatusCode::BAD_REQUEST, &message);
        assert!(
            matches!(
                classify_error(&err, 0, 5, RATE_LIMIT_RETRY_THRESHOLD),
                RetryDecision::RetryWithModelBoundStateStrip
            ),
            "order 400 routes to the persisted model-bound strip, got {:?}",
            classify_error(&err, 0, 5, RATE_LIMIT_RETRY_THRESHOLD)
        );
        assert!(
            matches!(
                classify_error(&err, 0, 0, RATE_LIMIT_RETRY_THRESHOLD),
                RetryDecision::RetryWithModelBoundStateStrip
            ),
            "the model-bound arm stays in front of the max_retries == 0 gate"
        );
        // `classify_api_400_non_encrypted_is_fatal` is unchanged: a 400 that
        // names no model-bound family is still Fatal.
        let unrelated = api_err(StatusCode::BAD_REQUEST, "Invalid model parameter");
        assert!(matches!(
            classify_error(&unrelated, 0, 5, RATE_LIMIT_RETRY_THRESHOLD),
            RetryDecision::Fatal(_)
        ));
    }

    // XW-ORPHAN-1 (apex-ayl.74): the BRICK path itself, flipped. Both
    // phrasings hit NO classifier family today — class (a) vLLM pydantic
    // dotted-id (LIVE, verbatim fragment sha256:1f591ef070d9) and class (b)
    // Azure `.call_id` orphan (PREDICTION, qwen preplan H-1) — so
    // `classify_error` falls through to the Fatal tail (:186): terminal on a
    // 400 (`is_retryable_api_status` excludes 400), every later prompt
    // re-sends the same history and 400s again — BRICK until compaction
    // rewrites it. The .74 fix lands the two additive arms (tdd-74 §2.1) in
    // `is_model_bound_history_error`; this pin asserts the decision flip.
    // Messages run through the exact user-facing pipeline (structured
    // unwrap + 280 cap) the classifier sees. Fixture provenance:
    // xai-grok-sampling-types/testdata/xw_orphan/PROVENANCE.md.
    const XW_ORPHAN_VLLM_PYDANTIC_400_BODY: &str = include_str!(
        "../../xai-grok-sampling-types/testdata/xw_orphan/vllm_pydantic_400_body.json"
    );
    const XW_ORPHAN_AZURE_CALLID_400_BODY: &str = include_str!(
        "../../xai-grok-sampling-types/testdata/xw_orphan/azure_callid_orphan_400_body.json"
    );

    #[test]
    fn xw_orphan_unclassified_400s_now_strip_not_fatal() {
        for (label, body) in [
            ("class-(a) vLLM pydantic dotted-id", XW_ORPHAN_VLLM_PYDANTIC_400_BODY),
            ("class-(b) Azure `.call_id` orphan", XW_ORPHAN_AZURE_CALLID_400_BODY),
        ] {
            let message = xai_grok_sampling_types::user_facing_api_error_message(
                StatusCode::BAD_REQUEST,
                body.as_bytes(),
            );
            let err = api_err(StatusCode::BAD_REQUEST, &message);
            let decision = classify_error(&err, 0, 5, RATE_LIMIT_RETRY_THRESHOLD);
            assert!(
                matches!(decision, RetryDecision::RetryWithModelBoundStateStrip),
                "{label}: the unclassified-400 BRICK path (Fatal tail, retry.rs:186) must flip to the model-bound strip; decision: {decision:?}"
            );
        }
    }

    #[test]
    fn classify_payload_too_large_strips_images() {
        let err = api_err(StatusCode::PAYLOAD_TOO_LARGE, "too big");
        assert!(matches!(
            classify_error(&err, 0, 5, RATE_LIMIT_RETRY_THRESHOLD),
            RetryDecision::RetryWithImageStrip
        ));
    }

    #[test]
    fn classify_image_processing_error_400_strips_images() {
        let err = api_err(StatusCode::BAD_REQUEST, "Could not process image");
        assert!(matches!(
            classify_error(&err, 0, 5, RATE_LIMIT_RETRY_THRESHOLD),
            RetryDecision::RetryWithImageStrip
        ));
    }

    #[test]
    fn classify_many_image_dimension_400_strips_images() {
        let err = api_err(
            StatusCode::BAD_REQUEST,
            "invalid_request_error: messages.0.content.4.image.source.base64.data: \
             At least one of the image dimensions exceed max allowed size for \
             many-image requests: 2000 pixels",
        );
        assert!(matches!(
            classify_error(&err, 0, 5, RATE_LIMIT_RETRY_THRESHOLD),
            RetryDecision::RetryWithImageStrip
        ));
    }

    #[test]
    fn classify_image_processing_error_500_wrapped_strips_images() {
        let err = api_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "upstream: 400 Bad Request: Could not process image",
        );
        assert!(matches!(
            classify_error(&err, 0, 5, RATE_LIMIT_RETRY_THRESHOLD),
            RetryDecision::RetryWithImageStrip
        ));
    }

    #[test]
    fn classify_image_processing_error_takes_priority_over_5xx_retry() {
        let err = api_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not process image: bad format",
        );
        assert!(
            err.is_retryable(),
            "500 is retryable without the image-processing guard"
        );
        assert!(matches!(
            classify_error(&err, 0, 5, RATE_LIMIT_RETRY_THRESHOLD),
            RetryDecision::RetryWithImageStrip
        ));
    }

    #[test]
    fn classify_image_400_strips_even_with_should_retry_false() {
        let err = SamplingError::Api {
            status: StatusCode::BAD_REQUEST,
            message: "some future wording without the legacy phrase".into(),
            model_metadata: None,
            retry_after_secs: None,
            should_retry: Some(false),
            error_code: Some(ApiErrorCode::InvalidImage),
        };
        assert!(matches!(
            classify_error(&err, 0, 5, RATE_LIMIT_RETRY_THRESHOLD),
            RetryDecision::RetryWithImageStrip
        ));
    }

    #[test]
    fn classify_image_stream_error_strips_instead_of_blind_retry() {
        let err = SamplingError::StreamError {
            error_type: "invalid_request_error".into(),
            message: "Base64 string of provided image cannot be decoded.".into(),
            code: Some(ApiErrorCode::InvalidImage),
        };
        assert!(matches!(
            classify_error(&err, 0, 5, RATE_LIMIT_RETRY_THRESHOLD),
            RetryDecision::RetryWithImageStrip
        ));

        let unrelated = SamplingError::StreamError {
            error_type: "overloaded_error".into(),
            message: "The server is overloaded.".into(),
            code: None,
        };
        assert!(!matches!(
            classify_error(&unrelated, 0, 5, RATE_LIMIT_RETRY_THRESHOLD),
            RetryDecision::RetryWithImageStrip
        ));
    }

    #[test]
    fn classify_deterministic_in_stream_error_is_fatal() {
        // C3 wire shape: the proxy (LiteLLM) fails mid-stream with an opaque
        // error and no structured code; re-sending the same payload cannot
        // change the outcome, so the retry budget must not be burned.
        let err = SamplingError::StreamError {
            error_type: "unknown".into(),
            message: "litellm.APIError: Response API in-stream error".into(),
            code: None,
        };
        match classify_error(&err, 0, 5, RATE_LIMIT_RETRY_THRESHOLD) {
            RetryDecision::Fatal(SamplingError::StreamError { message, .. }) => {
                assert!(message.contains("Response API in-stream error"));
            }
            other => panic!("expected Fatal for deterministic in-stream error, got {other:?}"),
        }
        // Over-capacity in-stream text is the same class.
        let over_capacity = SamplingError::StreamError {
            error_type: "unknown".into(),
            message: "litellm.APIError: over capacity".into(),
            code: None,
        };
        assert!(matches!(
            classify_error(&over_capacity, 0, 5, RATE_LIMIT_RETRY_THRESHOLD),
            RetryDecision::Fatal(_)
        ));
        // Narrowness: a transient in-stream blip stays retryable — only the
        // deterministic text set stops the retry.
        let transient = SamplingError::StreamError {
            error_type: "overloaded_error".into(),
            message: "The server is overloaded.".into(),
            code: None,
        };
        assert!(!matches!(
            classify_error(&transient, 0, 5, RATE_LIMIT_RETRY_THRESHOLD),
            RetryDecision::Fatal(_)
        ));
    }

    #[test]
    fn classify_rate_limited_uses_retry_after() {
        let err = api_err_with_retry_after(StatusCode::TOO_MANY_REQUESTS, 7);
        match classify_error(&err, 0, 5, RATE_LIMIT_RETRY_THRESHOLD) {
            RetryDecision::RetryWithBackoff {
                backoff,
                is_rate_limited,
            } => {
                assert!(is_rate_limited);
                assert_eq!(backoff, Duration::from_secs(7));
            }
            other => panic!("expected RetryWithBackoff, got {other:?}"),
        }
    }

    #[test]
    fn tpm_429_with_retry_after_backs_off_despite_size_text() {
        // A TPM 429 often carries size wording ("Request too large for model...") plus a Retry-After promising capacity later
        // The size veto must not fast-fail it
        let err = SamplingError::Api {
            status: StatusCode::TOO_MANY_REQUESTS,
            message: "Request too large for model: Limit 30000, Requested 50000 tokens per min"
                .to_string(),
            model_metadata: None,
            retry_after_secs: Some(7),
            should_retry: None,
            error_code: None,
        };
        match classify_error(&err, 0, 5, RATE_LIMIT_RETRY_THRESHOLD) {
            RetryDecision::RetryWithBackoff {
                is_rate_limited, ..
            } => assert!(is_rate_limited),
            other => panic!("expected RetryWithBackoff, got {other:?}"),
        }
        // Without Retry-After the same message fast-fails: the request exceeds the per-minute cap outright and retrying is futile
        let no_retry_after = api_err(
            StatusCode::TOO_MANY_REQUESTS,
            "Request too large for model: Limit 30000, Requested 50000 tokens per min",
        );
        assert!(matches!(
            classify_error(&no_retry_after, 0, 5, RATE_LIMIT_RETRY_THRESHOLD),
            RetryDecision::Fatal(_)
        ));
    }

    #[test]
    fn rate_limit_retry_layer_splits_by_threshold() {
        let err = api_err_with_retry_after(StatusCode::TOO_MANY_REQUESTS, 5);
        assert!(
            matches!(
                classify_error(&err, 0, 15, RATE_LIMIT_RETRY_DISABLED),
                RetryDecision::Fatal(_)
            ),
            "disabled threshold must surface the first 429, not wait internally"
        );
        assert!(
            matches!(
                classify_error(&err, 0, 15, RATE_LIMIT_RETRY_THRESHOLD),
                RetryDecision::RetryWithBackoff {
                    is_rate_limited: true,
                    ..
                }
            ),
            "default threshold keeps the sampler's own 429 retry"
        );
    }

    #[test]
    fn classify_rate_limited_capped_at_threshold() {
        let err = api_err(StatusCode::TOO_MANY_REQUESTS, "slow");
        match classify_error(&err, 1, 5, RATE_LIMIT_RETRY_THRESHOLD) {
            RetryDecision::Fatal(SamplingError::Api { status, .. }) => {
                assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
            }
            other => panic!("expected Fatal at threshold, got {other:?}"),
        }
    }

    #[test]
    fn zero_retry_budget_never_reuses_a_model_output_cap() {
        for err in [
            api_err(StatusCode::INTERNAL_SERVER_ERROR, "boom"),
            api_err(StatusCode::PAYLOAD_TOO_LARGE, "too big"),
            api_err(StatusCode::BAD_REQUEST, "Could not process image"),
            SamplingError::EmptyResponse {
                context: xai_grok_sampling_types::EmptyResponseContext {
                    reason: xai_grok_sampling_types::EmptyReason::NoVisibleContent,
                    had_reasoning: false,
                    content_len: 0,
                    tool_call_count: 0,
                    finish_reason: Some("stop".into()),
                    completion_tokens: Some(1),
                    reasoning_tokens: Some(0),
                    prompt_tokens: Some(10),
                    model: "m".into(),
                    first_choice_seen: true,
                },
            },
        ] {
            assert!(matches!(
                classify_error(&err, 0, 0, RATE_LIMIT_RETRY_THRESHOLD),
                RetryDecision::Fatal(_)
            ));
        }
    }

    #[test]
    fn classify_5xx_first_retry_rebuilds_client() {
        let err = api_err(StatusCode::INTERNAL_SERVER_ERROR, "boom");
        match classify_error(&err, 0, 5, RATE_LIMIT_RETRY_THRESHOLD) {
            RetryDecision::RetryWithClientRebuild { backoff } => {
                assert!(backoff >= Duration::from_millis(1600));
            }
            other => panic!("expected RetryWithClientRebuild, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn transport_failure_first_retry_skips_the_server_backoff() {
        const CONNECT_GUARD: Duration = Duration::from_secs(5);

        let send_err = tokio::time::timeout(CONNECT_GUARD, reqwest::get("http://127.0.0.1:0"))
            .await
            .expect("port 0 connect fails well within the guard")
            .expect_err("connecting to port 0 must fail");
        let err = SamplingError::Http(send_err);

        match classify_error(&err, 0, 5, RATE_LIMIT_RETRY_THRESHOLD) {
            RetryDecision::RetryWithClientRebuild { backoff } => assert!(
                backoff >= Duration::from_millis(160) && backoff <= Duration::from_millis(240),
                "transport rebuild must not wait the 2s server backoff: {backoff:?}"
            ),
            other => panic!("expected RetryWithClientRebuild, got {other:?}"),
        }

        match classify_error(&err, 1, 5, RATE_LIMIT_RETRY_THRESHOLD) {
            RetryDecision::Retry { backoff } => {
                assert!(backoff >= Duration::from_millis(3200), "{backoff:?}");
            }
            other => panic!("expected Retry, got {other:?}"),
        }
    }

    #[test]
    fn classify_cloudflare_522_is_retryable() {
        let err = api_err(
            StatusCode::from_u16(522).unwrap(),
            "Connection to Grok timed out or was interrupted. (HTTP 522).",
        );
        match classify_error(&err, 0, 15, RATE_LIMIT_RETRY_THRESHOLD) {
            RetryDecision::RetryWithClientRebuild { .. } => {}
            other => panic!("expected RetryWithClientRebuild for 522, got {other:?}"),
        }
        match classify_error(&err, 1, 15, RATE_LIMIT_RETRY_THRESHOLD) {
            RetryDecision::Retry { .. } => {}
            other => panic!("expected Retry for 522 attempt 2, got {other:?}"),
        }
    }

    #[test]
    fn classify_cloudflare_525_is_fatal_even_with_should_retry_true() {
        for should_retry in [None, Some(true)] {
            let err = SamplingError::Api {
                status: StatusCode::from_u16(525).unwrap(),
                message: "Secure connection to Grok failed. (HTTP 525).".into(),
                model_metadata: None,
                retry_after_secs: None,
                should_retry,
                error_code: None,
            };
            match classify_error(&err, 0, 15, RATE_LIMIT_RETRY_THRESHOLD) {
                RetryDecision::Fatal(SamplingError::Api { status, .. }) => {
                    assert_eq!(status.as_u16(), 525);
                }
                other => panic!("expected Fatal for 525 ({should_retry:?}), got {other:?}"),
            }
        }
    }

    #[test]
    fn classify_clamps_and_jitters_retry_after_on_generic_path_but_not_on_429() {
        let edge = api_err_with_retry_after(StatusCode::from_u16(522).unwrap(), 120);
        match classify_error(&edge, 1, 15, RATE_LIMIT_RETRY_THRESHOLD) {
            RetryDecision::Retry { backoff } => {
                assert!(backoff >= Duration::from_secs(24), "got {backoff:?}");
                assert!(backoff <= Duration::from_secs(36), "got {backoff:?}");
            }
            other => panic!("expected Retry for 522, got {other:?}"),
        }

        let rate_limited = api_err_with_retry_after(StatusCode::TOO_MANY_REQUESTS, 120);
        match classify_error(&rate_limited, 0, 15, RATE_LIMIT_RETRY_THRESHOLD) {
            RetryDecision::RetryWithBackoff { backoff, .. } => {
                assert_eq!(backoff, Duration::from_secs(120));
            }
            other => panic!("expected RetryWithBackoff for 429, got {other:?}"),
        }
    }

    #[test]
    fn classify_5xx_subsequent_retry_uses_plain_retry() {
        let err = api_err(StatusCode::BAD_GATEWAY, "boom");
        match classify_error(&err, 1, 5, RATE_LIMIT_RETRY_THRESHOLD) {
            RetryDecision::Retry { backoff } => {
                assert!(backoff >= Duration::from_millis(3200));
            }
            other => panic!("expected Retry, got {other:?}"),
        }
    }

    #[test]
    fn classify_5xx_exhausted_retries_is_fatal() {
        let err = api_err(StatusCode::SERVICE_UNAVAILABLE, "boom");
        match classify_error(&err, 4, 5, RATE_LIMIT_RETRY_THRESHOLD) {
            RetryDecision::Fatal(SamplingError::Api { .. }) => {}
            other => panic!("expected Fatal, got {other:?}"),
        }
    }

    #[test]
    fn classify_event_stream_error_is_retryable() {
        let err = SamplingError::EventStreamError("connection reset".into());
        match classify_error(&err, 0, 5, RATE_LIMIT_RETRY_THRESHOLD) {
            RetryDecision::RetryWithClientRebuild { .. } => {}
            other => panic!("expected RetryWithClientRebuild, got {other:?}"),
        }
    }

    #[test]
    fn classify_stream_error_is_retryable() {
        let err = SamplingError::StreamError {
            error_type: "transient".into(),
            message: "x".into(),
            code: None,
        };
        match classify_error(&err, 0, 5, RATE_LIMIT_RETRY_THRESHOLD) {
            RetryDecision::RetryWithClientRebuild { .. } => {}
            other => panic!("expected RetryWithClientRebuild for StreamError, got {other:?}"),
        }
    }

    #[test]
    fn classify_idle_timeout_is_fatal() {
        let err = SamplingError::IdleTimeout { elapsed_secs: 300 };
        match classify_error(&err, 0, 5, RATE_LIMIT_RETRY_THRESHOLD) {
            RetryDecision::Fatal(SamplingError::IdleTimeout { elapsed_secs: 300 }) => {}
            other => panic!("expected Fatal(IdleTimeout), got {other:?}"),
        }
    }

    #[test]
    fn classify_invalid_config_is_fatal() {
        let err = SamplingError::InvalidConfiguration("missing model");
        assert!(matches!(
            classify_error(&err, 0, 5, RATE_LIMIT_RETRY_THRESHOLD),
            RetryDecision::Fatal(SamplingError::InvalidConfiguration(_))
        ));
    }

    #[test]
    fn classify_api_400_non_encrypted_is_fatal() {
        let err = api_err(StatusCode::BAD_REQUEST, "Invalid model parameter");
        assert!(matches!(
            classify_error(&err, 0, 5, RATE_LIMIT_RETRY_THRESHOLD),
            RetryDecision::Fatal(_)
        ));
    }

    fn serialization_err() -> SamplingError {
        SamplingError::Serialization(serde_json::from_str::<i32>("not a number").unwrap_err())
    }

    #[test]
    fn clone_error_preserves_serialization_and_non_retryability() {
        let cloned = clone_error(&serialization_err());
        assert!(
            matches!(cloned, SamplingError::Serialization(_)),
            "expected Serialization, got {cloned:?}"
        );
        assert!(!cloned.is_retryable());
        assert!(
            cloned.to_string().contains("line 1 column"),
            "original position text must survive the clone: {cloned}"
        );
    }

    #[test]
    fn clone_error_preserves_stream_error_code() {
        let cloned = clone_error(&SamplingError::StreamError {
            error_type: "invalid_request_error".into(),
            message: "bad image".into(),
            code: Some(ApiErrorCode::InvalidImage),
        });
        let SamplingError::StreamError { code, .. } = &cloned else {
            panic!("expected StreamError, got {cloned:?}");
        };
        assert_eq!(*code, Some(ApiErrorCode::InvalidImage));
        assert!(cloned.is_image_processing_error());
    }

    #[test]
    fn classify_serialization_is_fatal_on_first_attempt() {
        match classify_error(&serialization_err(), 0, 15, RATE_LIMIT_RETRY_THRESHOLD) {
            RetryDecision::Fatal(SamplingError::Serialization(_)) => {}
            other => panic!("expected Fatal(Serialization) on attempt 1, got {other:?}"),
        }
    }

    #[test]
    fn format_includes_retry_prefix_when_count_present() {
        let err = SamplingError::auth_unknown("bad");
        let s = format_sampling_error(&err, Some(3));
        assert!(s.starts_with("Request failed after 3 retries."));
    }

    #[test]
    fn format_omits_retry_prefix_when_count_absent() {
        let err = SamplingError::auth_unknown("bad");
        let s = format_sampling_error(&err, None);
        assert!(!s.starts_with("Request failed after"));
        assert!(s.starts_with("Authentication failed:"));
    }

    #[test]
    fn format_includes_status_hint_for_known_codes() {
        let err = api_err(StatusCode::PAYLOAD_TOO_LARGE, "big");
        let s = format_sampling_error(&err, None);
        assert!(s.contains("HTTP 413"));
        assert!(s.contains("request too large"));
    }

    #[test]
    fn format_idle_timeout_includes_elapsed_secs() {
        let err = SamplingError::IdleTimeout { elapsed_secs: 240 };
        let s = format_sampling_error(&err, None);
        assert!(s.contains("240s"));
    }

    #[test]
    fn should_retry_false_overrides_retryable_status() {
        let err = SamplingError::Api {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: "boom".into(),
            model_metadata: None,
            retry_after_secs: None,
            should_retry: Some(false),
            error_code: None,
        };
        assert!(matches!(
            classify_error(&err, 0, 15, RATE_LIMIT_RETRY_THRESHOLD),
            RetryDecision::Fatal(_)
        ));
    }

    #[test]
    fn context_length_overflow_is_fatal_even_as_500() {
        let err = SamplingError::Api {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: "none: The prompt is too long for this model's context window.".into(),
            model_metadata: None,
            retry_after_secs: None,
            should_retry: None,
            error_code: None,
        };
        assert!(matches!(
            classify_error(&err, 0, 15, RATE_LIMIT_RETRY_THRESHOLD),
            RetryDecision::Fatal(_)
        ));
    }

    #[test]
    fn drifted_size_overflow_wordings_are_fatal_on_turn_path() {
        // Size-worded errors with no code must fail fast, not burn the retry budget
        let api_500 = SamplingError::Api {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: "exceed_context_size_error: request (300000 tokens) exceeds the model \
                      context size"
                .into(),
            model_metadata: None,
            retry_after_secs: None,
            should_retry: None,
            error_code: None,
        };
        assert!(matches!(
            classify_error(&api_500, 0, 15, RATE_LIMIT_RETRY_THRESHOLD),
            RetryDecision::Fatal(_)
        ));

        let stream = SamplingError::StreamError {
            error_type: "BAD_REQUEST".into(),
            message: "Input length (300000 tokens) exceeds the maximum allowed length \
                      (200000 tokens)"
                .into(),
            code: None,
        };
        assert!(matches!(
            classify_error(&stream, 0, 15, RATE_LIMIT_RETRY_THRESHOLD),
            RetryDecision::Fatal(_)
        ));

        // Token-tier code with an opaque message: fatal, no strip.
        let coded = SamplingError::StreamError {
            error_type: "BAD_REQUEST".into(),
            message: "request rejected".into(),
            code: Some(xai_grok_sampling_types::ApiErrorCode::parse(
                "exceed_context_size_error",
            )),
        };
        assert!(matches!(
            classify_error(&coded, 0, 15, RATE_LIMIT_RETRY_THRESHOLD),
            RetryDecision::Fatal(_)
        ));
    }

    #[test]
    fn byte_size_coded_errors_get_image_strip_before_the_veto() {
        // Byte-size codes get the 413 remedy: strip images and retry once; the caller upgrades to Fatal when nothing is left to strip
        for code in ["413", "payload_too_large", "request_too_large"] {
            let coded = SamplingError::StreamError {
                error_type: "BAD_REQUEST".into(),
                message: "request rejected".into(),
                code: Some(xai_grok_sampling_types::ApiErrorCode::parse(code)),
            };
            assert!(
                matches!(
                    classify_error(&coded, 0, 15, RATE_LIMIT_RETRY_THRESHOLD),
                    RetryDecision::RetryWithImageStrip
                ),
                "expected image strip for coded {code}"
            );
        }
    }

    #[test]
    fn should_retry_true_falls_through_to_existing_logic() {
        let err = SamplingError::Api {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: "boom".into(),
            model_metadata: None,
            retry_after_secs: None,
            should_retry: Some(true),
            error_code: None,
        };
        assert!(matches!(
            classify_error(&err, 0, 15, RATE_LIMIT_RETRY_THRESHOLD),
            RetryDecision::RetryWithClientRebuild { .. }
        ));
    }

    #[test]
    fn should_retry_absent_falls_through() {
        let err = SamplingError::Api {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: "boom".into(),
            model_metadata: None,
            retry_after_secs: None,
            should_retry: None,
            error_code: None,
        };
        assert!(matches!(
            classify_error(&err, 0, 15, RATE_LIMIT_RETRY_THRESHOLD),
            RetryDecision::RetryWithClientRebuild { .. }
        ));
    }

    #[test]
    fn classify_doom_loop_detected_is_retry_with_immediate_backoff() {
        let err = SamplingError::DoomLoopDetected {
            triggers: vec!["tail_repetition:8@thinking".into()],
            aborted_at_chunk: None,
        };
        for retry_count in [0, 5, 99] {
            match classify_error(&err, retry_count, 2, RATE_LIMIT_RETRY_THRESHOLD) {
                RetryDecision::Retry { backoff } => {
                    assert!(backoff <= Duration::from_millis(250), "near-immediate");
                }
                other => panic!("expected Retry, got {other:?}"),
            }
        }
    }

    #[test]
    fn should_retry_false_on_429_is_fatal() {
        let err = SamplingError::Api {
            status: StatusCode::TOO_MANY_REQUESTS,
            message: "rate limited".into(),
            model_metadata: None,
            retry_after_secs: Some(10),
            should_retry: Some(false),
            error_code: None,
        };
        assert!(matches!(
            classify_error(&err, 0, 15, RATE_LIMIT_RETRY_THRESHOLD),
            RetryDecision::Fatal(_)
        ));
    }

    /// T14b (REQVALID-1 47a): the retry actor's ACTUAL classifier must treat
    /// `SamplingError::RequestValidation` as terminal — called with
    /// `max_retries = 3 > 0` so the decision cannot be the universal
    /// zero-budget Fatal gate. No retryable family (1-5), no 400-gate match,
    /// no image-strip / veto / rate-limit / doom-loop arm may claim it.
    #[test]
    fn request_validation_error_is_terminal_in_retry_classifier() {
        use xai_grok_sampling_types::request_validation::{ItemRef, RequestValidationError};
        let variants = [
            RequestValidationError::TooManyMessages { count: 100_001 },
            RequestValidationError::ItemTokenLimitExceeded {
                item: ItemRef::MessageItem(0),
                estimated_tokens: 10_001,
            },
            RequestValidationError::EncodedBodyTooLarge { bytes: 32_000_001 },
            RequestValidationError::CounterOverflow,
            RequestValidationError::AllocationFailed { bytes: 4 },
            RequestValidationError::PassLengthMismatch { counted: 5, actual: 6 },
            RequestValidationError::ItemEncodingFailed { item: ItemRef::Tool(1) },
        ];
        for variant in variants {
            let err = SamplingError::RequestValidation(variant);
            let decision = classify_error(&err, 0, 3, RATE_LIMIT_RETRY_THRESHOLD);
            assert!(
                matches!(decision, RetryDecision::Fatal(_)),
                "RequestValidation must classify Fatal (terminal), got: {decision:?}"
            );
            assert!(!err.is_retryable());
            assert!(!err.is_model_bound_history_error());
            assert!(!err.is_payload_too_large());
            assert!(!err.is_byte_size_overflow_coded());
            assert!(!err.is_retry_vetoed());
            assert!(!err.is_deterministic_in_stream_error());
            assert!(!err.is_rate_limited());
            assert!(!err.is_image_processing_error());
        }
    }

    /// T24 (REQVALID-1 47b): ALL 16 `RequestValidationError` variants —
    /// the 7 47a caps variants plus the 9 V1 invariant variants — must be
    /// terminal in the retry actor's ACTUAL classifier, and none may match
    /// a retryable classifier family (STOP-2 phrasing sweep, classifier
    /// half). GREEN in RED-2 by construction: the V1 variants exist since
    /// RED-1 and the classifier is unchanged (the RequestValidation arm
    /// hits the default Fatal branch), so this records honestly rather
    /// than pinning new behavior.
    #[test]
    fn v1_variants_terminal_in_retry_classifier() {
        use xai_grok_sampling_types::messages::MessageRole;
        use xai_grok_sampling_types::request_validation::{ItemRef, RequestValidationError};
        let variants = [
            RequestValidationError::TooManyMessages { count: 100_001 },
            RequestValidationError::ItemTokenLimitExceeded {
                item: ItemRef::MessageItem(0),
                estimated_tokens: 10_001,
            },
            RequestValidationError::EncodedBodyTooLarge { bytes: 32_000_001 },
            RequestValidationError::CounterOverflow,
            RequestValidationError::AllocationFailed { bytes: 4 },
            RequestValidationError::PassLengthMismatch { counted: 5, actual: 6 },
            RequestValidationError::ItemEncodingFailed { item: ItemRef::Tool(1) },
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
            let err = SamplingError::RequestValidation(variant);
            let decision = classify_error(&err, 0, 3, RATE_LIMIT_RETRY_THRESHOLD);
            assert!(
                matches!(decision, RetryDecision::Fatal(_)),
                "RequestValidation must classify Fatal (terminal), got: {decision:?} for {err}"
            );
            assert!(!err.is_retryable());
            assert!(!err.is_model_bound_history_error());
            assert!(!err.is_payload_too_large());
            assert!(!err.is_byte_size_overflow_coded());
            assert!(!err.is_retry_vetoed());
            assert!(!err.is_deterministic_in_stream_error());
            assert!(!err.is_rate_limited());
            assert!(!err.is_image_processing_error());
        }
    }
}

#[cfg(test)]
mod enc_boundary_mf6_tests {
    //! apex-mf6 (XW-ENC-AFFINITY-1) RED U2 dispatch + U3 arm — the
    //! SIG-ENC-BOUNDARY class dispatches to the SURGICAL arm at the
    //! classifier (above the model-bound check), while every other
    //! encrypted-family shape keeps the coarse family-1 route. Pre-cut:
    //! compile-fails (`RetryDecision::StripEncryptedAndRetry` absent and
    //! the phrasings classify to `RetryWithModelBoundStateStrip`).

    use super::*;
    use xai_grok_sampling_types::{ApiErrorCode, SentCredential, SamplingError};
    use reqwest::StatusCode;

    const SIG_ENC_503: &str = "litellm.ServiceUnavailableError: The deployment that produced this encrypted_content is currently unavailable (likely cooled down), and no deployment on the same encryption boundary is configured. Retry later or configure a deployment with the same (api_base, api_key).. Received Model Group=qwen3.8-27b";

    fn api_err(status: StatusCode, message: &str, code: Option<&str>) -> SamplingError {
        SamplingError::Api {
            status,
            message: message.to_string().into(),
            model_metadata: None,
            retry_after_secs: None,
            should_retry: None,
            error_code: code.map(|c| ApiErrorCode::Other(c.to_string())),
        }
    }

    /// U2 — DISPATCH (the RED assert per SDD §4.1): both SIG-ENC-BOUNDARY
    /// phrasings select the surgical arm at `classify_error` — NOT the
    /// coarse `RetryWithModelBoundStateStrip` (which today is where the
    /// family-1 predicate sends them). `max_retries = 3 > 0` so the
    /// decision cannot be the universal zero-budget Fatal gate.
    #[test]
    fn sig_enc_boundary_dispatches_surgical_arm_u2() {
        // 503 boundary (full + 280-capped, the live shape)
        for message in [SIG_ENC_503, &SIG_ENC_503[..280]] {
            let err = api_err(StatusCode::SERVICE_UNAVAILABLE, message, None);
            let decision = classify_error(&err, 0, 3, RATE_LIMIT_RETRY_THRESHOLD);
            assert!(
                matches!(decision, RetryDecision::StripEncryptedAndRetry),
                "SIG-ENC 503 must dispatch the surgical bulk-strip arm, got: {decision:?}"
            );
        }
        // 400 invalid_encrypted_content (code-shaped and phrasing-shaped)
        let err = api_err(
            StatusCode::BAD_REQUEST,
            "The encrypted content SYNTH could not be verified. Reason: Encrypted content could not be decrypted or parsed.",
            Some("invalid_encrypted_content"),
        );
        let decision = classify_error(&err, 0, 3, RATE_LIMIT_RETRY_THRESHOLD);
        assert!(
            matches!(decision, RetryDecision::StripEncryptedAndRetry),
            "SIG-ENC 400 must dispatch the surgical bulk-strip arm, got: {decision:?}"
        );
        let err = api_err(
            StatusCode::BAD_REQUEST,
            "The encrypted content SYNTH could not be verified. Reason: Encrypted content could not be decrypted or parsed.",
            None,
        );
        let decision = classify_error(&err, 0, 3, RATE_LIMIT_RETRY_THRESHOLD);
        assert!(
            matches!(decision, RetryDecision::StripEncryptedAndRetry),
            "SIG-ENC 400 (phrasing-only) must dispatch the surgical arm, got: {decision:?}"
        );
    }

    /// U3 — the catch-all holds: a family-5 (F5 content-array-too-long)
    /// 400 and a field-name-only encrypted 400 KEEP the coarse
    /// `RetryWithModelBoundStateStrip` route (the family-1 arm + all other
    /// needles stay the catch-all for other encrypted-family shapes, D3).
    #[test]
    fn non_sig_enc_encrypted_shapes_keep_coarse_route_u3() {
        let err = api_err(
            StatusCode::BAD_REQUEST,
            "Invalid 'input[3].content': array too long (maxItems: 0).",
            None,
        );
        let decision = classify_error(&err, 0, 3, RATE_LIMIT_RETRY_THRESHOLD);
        assert!(
            matches!(decision, RetryDecision::RetryWithModelBoundStateStrip),
            "F5 must keep the coarse model-bound arm, got: {decision:?}"
        );
        let err = api_err(
            StatusCode::BAD_REQUEST,
            "Could not decrypt the provided encrypted_content. Ensure the value is the unmodified encrypted_content from a previous response.",
            None,
        );
        let decision = classify_error(&err, 0, 3, RATE_LIMIT_RETRY_THRESHOLD);
        assert!(
            matches!(decision, RetryDecision::RetryWithModelBoundStateStrip),
            "field-name-only encrypted 400 must keep the coarse arm (family-1 catch-all), got: {decision:?}"
        );
    }

    /// U3 — placement: the surgical arm is NOT gated by the transport
    /// retry budget (mirror of the HY placement of the model-bound arm):
    /// `max_retries = 0` still dispatches the surgical arm for SIG-ENC.
    #[test]
    fn sig_enc_arm_not_gated_by_zero_budget_u3() {
        let err = api_err(StatusCode::SERVICE_UNAVAILABLE, SIG_ENC_503, None);
        let decision = classify_error(&err, 0, 0, RATE_LIMIT_RETRY_THRESHOLD);
        assert!(
            matches!(decision, RetryDecision::StripEncryptedAndRetry),
            "SIG-ENC must be recoverable at zero transport budget (HY placement), got: {decision:?}"
        );
    }
}
