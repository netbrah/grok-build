//! The actor's `Submit` handler spawns this task; it owns the retry loop and consumes a Layer 2 stream from the matching backend transform.
//! Cancellation is cooperative via `CancellationToken`.

use std::pin::pin;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

use futures_util::StreamExt;
use futures_util::stream::BoxStream;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

use xai_grok_sampling_types::{
    ApiErrorCode, ConversationRequest, ConversationResponse, EmptyResponseContext, SamplingError,
    SentCredential, error::Result as SamplingResult,
};

use crate::actor::request_metadata::{
    CompletionState, SamplingResultWithMetrics, merge_signal_labels,
};
use crate::client::{ApiBackend, SamplingClient};
use crate::config::{RetryPolicy, SamplerConfig};
use crate::provider::MultiAgentModeAnchor;
use crate::doom_loop_recovery::{FailedResponseCapture, append_recovery_context};
use crate::events::{SamplingErrorInfo, SamplingErrorKind, SamplingEvent, StripReason};
use crate::handle::CollectedSamplingResult;
use crate::metrics::InferenceLatencyStats;
use crate::retry::{
    self as retry_mod, RetryDecision, classify_error, clone_error, resolve_max_retries,
};
use crate::stream::responses::stream_responses_tracked;
use crate::stream::{
    stream_chat_completions, stream_generate_content, stream_interactions, stream_messages,
};
use crate::types::RequestId;

/// Default per-chunk idle timeout when neither config nor caller supplies one.
/// Matches the shell's session-level default of 5 minutes.
/// That is long enough for cold-start reasoning and short enough to detect dead streams before the user gives up.
const DEFAULT_IDLE_TIMEOUT_SECS: u64 = 300;

/// Public result returned by `SamplerHandle::submit_and_collect`.
pub type CompletionResult = Result<(ConversationResponse, InferenceLatencyStats), SamplingError>;

struct AttemptReport {
    outcome: AttemptOutcome,
    evidence:
        Option<xai_grok_sampling_types::conversation::native_search_history::NativeAttemptEvidence>,
}

impl From<AttemptOutcome> for AttemptReport {
    fn from(outcome: AttemptOutcome) -> Self {
        Self {
            outcome,
            evidence: None,
        }
    }
}

pub(crate) struct NativeCaptureSubmission {
    pub(crate) lease:
        Option<xai_grok_sampling_types::conversation::native_search_history::NativeCaptureLease>,
}

impl Drop for NativeCaptureSubmission {
    fn drop(&mut self) {
        if let Some(lease) = &self.lease {
            lease.finish();
        }
    }
}

struct NativeRequestGuard {
    request_id: RequestId,
    lease: Option<xai_grok_sampling_types::conversation::native_search_history::NativeCaptureLease>,
    events: mpsc::UnboundedSender<SamplingEvent>,
    admitted: bool,
    report_bytes: u64,
}

impl NativeRequestGuard {
    fn emit(
        &mut self,
        mut evidence: xai_grok_sampling_types::conversation::native_search_history::NativeAttemptEvidence,
    ) {
        use xai_grok_sampling_types::conversation::native_search_history::*;
        let Some(lease) = &self.lease else {
            return;
        };
        if lease.request() != self.request_id.as_str() {
            return;
        }
        self.admitted |= evidence.admitted;
        evidence.admitted |= self.admitted;
        if !evidence.admitted {
            evidence.blocks.clear();
            evidence.view_roles.clear();
            evidence.view_digests.clear();
        }
        let Ok(bytes) = native_encoded_len(&evidence, NATIVE_CONTROL_BYTES) else {
            lease.unavailable(NativeUnavailable::Capacity);
            return;
        };
        let Some(total) = self
            .report_bytes
            .checked_add(bytes)
            .filter(|n| lease.ceiling().is_ok_and(|ceiling| *n <= ceiling))
        else {
            lease.unavailable(NativeUnavailable::Capacity);
            return;
        };
        self.report_bytes = total;
        if self
            .events
            .send(SamplingEvent::NativeAttemptEvidence {
                request_id: self.request_id.clone(),
                lease: lease.clone(),
                evidence: NativeEvidenceEvent::Attempt(Arc::new(evidence)),
            })
            .is_err()
        {
            lease.unavailable(NativeUnavailable::Indeterminate);
        }
    }

    fn init_failed(&mut self, attempt: Option<u64>) {
        use xai_grok_sampling_types::conversation::native_search_history::*;
        if self.lease.is_none() {
            return;
        }
        let Some(attempt) = attempt else {
            return;
        };
        if let Some(lease) = &self.lease
            && let Err(reason) = lease.reserve_generation()
        {
            lease.unavailable(reason);
            return;
        }
        self.emit(NativeAttemptEvidence {
            attempt,
            admitted: self.admitted,
            response_started: false,
            provider_response_id: None,
            source_stop_reason: None,
            stream_complete: false,
            status: NativeResponseStatus::PartialTerminal(NativeUnavailable::Failed),
            blocks: Vec::new(),
            usage: std::collections::BTreeMap::new(),
            messages_metadata: NativeMessagesCapture::empty_failed(),
            latency_ms: None,
            http_dispatches: 0,
            observed_bytes: 0,
            failed_block: None,
            view_roles: Vec::new(),
            view_digests: Vec::new(),
        });
    }
}

impl Drop for NativeRequestGuard {
    fn drop(&mut self) {
        if let Some(lease) = &self.lease
            && self.events.send(SamplingEvent::NativeAttemptEvidence {
                request_id: self.request_id.clone(), lease: lease.clone(),
                evidence: xai_grok_sampling_types::conversation::native_search_history::NativeEvidenceEvent::End,
            }).is_err()
        {
            lease.finish();
        }
    }
}

#[derive(Debug)]
enum AttemptOutcome {
    /// Stream emitted [`SamplingEvent::Completed`] with a non-empty response.
    Completed {
        response: Box<ConversationResponse>,
        metrics: InferenceLatencyStats,
    },
    /// Stream emitted [`SamplingEvent::Completed`] but the response was empty (no text, no tool calls).
    /// The retry loop treats this as a transient failure (the model returned reasoning-only or the stream was truncated).
    /// Metrics from the empty attempt are discarded; a successful retry produces fresh ones.
    Empty {
        context: EmptyResponseContext,
        doom_loop_signals: Vec<String>,
    },
    /// Stream emitted [`SamplingEvent::Failed`].
    /// The captured raw error is what the retry loop classifies.
    /// If no rich error was captured (e.g. the failure was synthesised inside the L2 transform), `error` was rebuilt from the [`SamplingErrorInfo`].
    Failed {
        error: SamplingError,
        doom_loop_signals: Vec<String>,
        recovery_items: Vec<xai_grok_sampling_types::ConversationItem>,
    },
    /// `cancel_token` fired mid-attempt.
    /// The retry loop bails out without further attempts.
    Cancelled,
    /// Failed to construct the underlying raw stream (e.g., HTTP connect error before any chunks arrive).
    InitFailed { error: SamplingError },
}

/// Run a single sampling request to completion (or final failure).
///
/// Returns the request id (so the actor can clean it up from `active_requests` via
/// [`tokio::task::JoinSet::join_next`]) and the `<multi_agent_mode>` anchor as it stands after
/// this request's egress (STABLE-REMINDER-1, apex-ayl.110 — the actor writes it back to the
/// per-session state; a request that never reached the responses seam returns it unchanged).
pub(crate) async fn run_request_task(
    request_id: RequestId,
    request: ConversationRequest,
    config: SamplerConfig,
    retry_policy: RetryPolicy,
    event_tx: mpsc::UnboundedSender<SamplingEvent>,
    cancel_token: CancellationToken,
    completion: Option<oneshot::Sender<CollectedSamplingResult>>,
    multi_agent_mode_anchor: Option<MultiAgentModeAnchor>,
) -> (RequestId, Option<MultiAgentModeAnchor>) {
    run_request_task_with_native_capture(
        request_id,
        request,
        config,
        retry_policy,
        event_tx,
        cancel_token,
        completion,
        multi_agent_mode_anchor,
        None,
    )
    .await
}

pub(crate) async fn run_request_task_with_native_capture(
    request_id: RequestId,
    request: ConversationRequest,
    config: SamplerConfig,
    retry_policy: RetryPolicy,
    event_tx: mpsc::UnboundedSender<SamplingEvent>,
    cancel_token: CancellationToken,
    completion: Option<oneshot::Sender<CollectedSamplingResult>>,
    multi_agent_mode_anchor: Option<MultiAgentModeAnchor>,
    native: Option<
        xai_grok_sampling_types::conversation::native_search_history::NativeCaptureLease,
    >,
) -> (RequestId, Option<MultiAgentModeAnchor>) {
    let mut native_guard = NativeRequestGuard {
        request_id: request_id.clone(),
        lease: native,
        events: event_tx.clone(),
        admitted: false,
        report_bytes: 0,
    };
    // STABLE-REMINDER-1 (apex-ayl.110): the per-session `<multi_agent_mode>`
    // anchor, cloned from the actor state at Submit; the responses egress
    // may update it, and it is returned for the actor's write-back.
    let mut d_anchor = multi_agent_mode_anchor;
    let mut completion = CompletionState::new(completion);
    let idle_timeout = Duration::from_secs(
        config
            .idle_timeout_secs
            .unwrap_or(DEFAULT_IDLE_TIMEOUT_SECS),
    );
    let configured_max_retries = config.max_retries.or(Some(retry_policy.max_retries));
    let max_retries = if configured_max_retries == Some(0) {
        0
    } else {
        resolve_max_retries(configured_max_retries)
    };

    // Build the initial client
    // Configuration errors here are fatal (no point retrying with the same broken config)
    let mut client = match SamplingClient::new(config.clone()) {
        Ok(c) => c,
        Err(err) => {
            let terminal_event_queued = emit_failed(&event_tx, &request_id, &err);
            send_completion(&mut completion, Err(err), terminal_event_queued);
            return (request_id, d_anchor);
        }
    };

    let sampling_span = crate::sampling_log::request_span(
        &request_id,
        &config.model,
        &format!("{:?}", client.api_backend()),
        &config.base_url,
        &client.auth_info(),
    );
    if let Some(eff) = config.reasoning_effort {
        sampling_span.record("reasoning_effort", eff.as_ref());
    }

    let mut request = request;
    let mut native_attempt = 0u64;
    let mut retry_count: u32 = 0;
    // Doom-loop recovery keeps its own resample budget, independent of the transport/empty budget above
    let doom_policy = config.doom_loop_recovery;
    let doom_max_retries = doom_policy.map_or(0, |p| p.max_retries);
    let mut doom_retry_count: u32 = 0;
    let output_observed = Arc::new(AtomicBool::new(false));

    loop {
        sampling_span.record(
            "total_attempts",
            (retry_count + doom_retry_count + 1) as i64,
        );
        if cancel_token.is_cancelled() {
            handle_cancellation(&event_tx, &request_id, &mut completion);
            return (request_id, d_anchor);
        }
        let native_ordinal = native_attempt.checked_add(1);
        if let Some(ordinal) = native_ordinal {
            native_attempt = ordinal;
        }

        if client.api_backend() != ApiBackend::Messages
            && request.native_history.as_ref().is_some_and(|native| {
                native.context().requirement()
                    == xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::Selected
            })
        {
            request.invalidate_encoded();
            let error = SamplingError::from(
                xai_grok_sampling_types::request_validation::RequestValidationError::NativeHistory {
                    reason: xai_grok_sampling_types::conversation::native_search_history::NativePlanRefusal::StaleContext,
                },
            );
            native_guard.init_failed(native_ordinal);
            let terminal_event_queued = emit_failed(&event_tx, &request_id, &error);
            send_completion(&mut completion, Err(error), terminal_event_queued);
            return (request_id, d_anchor);
        }

        // REQVALID-1 47b (D-5, SP-2): the retry loop owns the messages-wire
        // encode across the attempt boundary — encode once (pre-HTTP
        // validation included) and reuse the exact carrier bytes on backoff
        // retries; every post-encode request mutation calls
        // `invalidate_encoded` so a mutated request re-encodes next
        // iteration. A pre-HTTP validation failure is terminal, same as a
        // classifier Fatal for an invalid request.
        if client.api_backend() == ApiBackend::Messages && request.encoded.is_none() {
            match client.encode_conversation_messages(&request) {
                Ok(carrier) => request.encoded = Some(carrier),
                Err(err) => {
                    native_guard.init_failed(native_ordinal);
                    let terminal_event_queued = emit_failed(&event_tx, &request_id, &err);
                    send_completion(&mut completion, Err(err), terminal_event_queued);
                    return (request_id, d_anchor);
                }
            }
        }

        // Once the resample budget is spent, the attempt runs with the abort disarmed so it can complete and be accepted as-is
        let doom_check = doom_policy.filter(|_| doom_retry_count < doom_max_retries);
        let outcome = run_one_attempt(
            &client,
            request.clone(),
            request_id.clone(),
            idle_timeout,
            &event_tx,
            &cancel_token,
            doom_check,
            Arc::clone(&output_observed),
            &mut d_anchor,
            native_guard
                .lease
                .clone()
                .filter(|_| native_ordinal.is_some()),
            native_ordinal.unwrap_or(0),
            config
                .extra_headers
                .get(xai_grok_sampling_types::ENC_AFFINITY_PIN_HEADER)
                .map(|value| value.as_str())
                .filter(|value| !value.is_empty()),
        )
        .instrument(sampling_span.clone())
        .await;

        let effective_max_retries =
            if retry_policy.retry_only_before_output && output_observed.load(Ordering::Relaxed) {
                0
            } else {
                max_retries
            };

        let AttemptReport { outcome, evidence } = outcome;
        if let Some(evidence) = evidence {
            native_guard.emit(evidence);
        }
        match outcome {
            AttemptOutcome::Completed {
                mut response,
                mut metrics,
            } => {
                completion.merge_doom_loop_signals(
                    response
                        .doom_loop_signals
                        .iter()
                        .map(|signal| signal.raw.clone()),
                );
                metrics.attempts = retry_count + doom_retry_count + 1;
                if let Some(policy) = doom_policy {
                    let confident = policy.confident_triggers(&response.doom_loop_signals);
                    if !confident.is_empty() {
                        tracing::warn!(
                            target: crate::sampling_log::TARGET,
                            triggers = ?confident,
                            attempt = doom_retry_count + 1,
                            outcome = "accepted_after_budget",
                            "doom-loop recovery: resample budget spent; accepting as-is"
                        );
                    }
                }
                // Record token usage on the sampling span alongside effort
                if let Some(usage) = response.usage.as_ref() {
                    sampling_span.record("output_tokens", usage.completion_tokens);
                    sampling_span.record("reasoning_tokens", usage.reasoning_tokens);
                }
                // XW-ENC-AFFINITY-1 (apex-mf6): record the pin the client
                // sent (or None — never an empty string) on every reasoning
                // item + carrier of this response — the mint provenance the
                // send-time gate and the switch projector consult later
                // (store-side only; the wire shape is untouched).
                xai_grok_sampling_types::stamp_reasoning_mint_tag(
                    &mut response.items,
                    config
                        .extra_headers
                        .get(xai_grok_sampling_types::ENC_AFFINITY_PIN_HEADER)
                        .map(|value| value.as_str())
                        .filter(|value| !value.is_empty()),
                );
                // Emit Completed only after the loop succeeds; the L2 stream's terminal event was suppressed by `run_one_attempt`
                let terminal_event_queued = event_tx
                    .send(SamplingEvent::Completed {
                        request_id: request_id.clone(),
                        response: response.clone(),
                        metrics: metrics.clone(),
                    })
                    .is_ok();
                send_completion(
                    &mut completion,
                    Ok((*response, metrics)),
                    terminal_event_queued,
                );
                return (request_id, d_anchor);
            }
            AttemptOutcome::Empty {
                context,
                doom_loop_signals,
            } => {
                completion.merge_doom_loop_signals(doom_loop_signals);
                tracing::warn!(
                    target: crate::sampling_log::TARGET,
                    empty_response = true,
                    empty_reason = context.reason.as_ref(),
                    had_reasoning = context.had_reasoning,
                    content_len = context.content_len,
                    tool_call_count = context.tool_call_count,
                    completion_tokens = context.completion_tokens.unwrap_or(0),
                    reasoning_tokens = context.reasoning_tokens.unwrap_or(0),
                    finish_reason = context.finish_reason_str(),
                    first_choice_seen = context.first_choice_seen,
                    model = %context.model,
                    "empty response from model: {reason} (retrying)",
                    reason = context.reason,
                );
                let err = SamplingError::EmptyResponse { context };
                if !apply_retry_decision(
                    &err,
                    &mut retry_count,
                    effective_max_retries,
                    &retry_policy,
                    &event_tx,
                    &request_id,
                    &mut request,
                    &mut client,
                    &config,
                    &cancel_token,
                    &mut completion,
                    &sampling_span,
                )
                .await
                {
                    return (request_id, d_anchor);
                }
            }
            AttemptOutcome::Failed {
                error,
                doom_loop_signals,
                recovery_items,
            } => {
                completion.merge_doom_loop_signals(doom_loop_signals);
                // Doom-loop resamples run on their own budget and never consult the transport classifier
                // No classifier change can silently debit the transport budget for a doom failure
                if let SamplingError::DoomLoopDetected { .. } = &error {
                    // Callers that opted into `retry_only_before_output` cannot retract text already handed to them
                    // A resample would leave the poisoned prefix in the accepted output, so fail the request instead
                    if retry_policy.retry_only_before_output
                        && output_observed.load(Ordering::Relaxed)
                    {
                        let terminal_event_queued = emit_failed(&event_tx, &request_id, &error);
                        send_completion(
                            &mut completion,
                            Err(clone_error(&error)),
                            terminal_event_queued,
                        );
                        return (request_id, d_anchor);
                    }
                    let backoff = retry_mod::doom_loop_backoff(doom_retry_count + 1);
                    doom_retry_count += 1;
                    let (recovery_triggers, aborted_at_chunk) = match &error {
                        SamplingError::DoomLoopDetected {
                            triggers,
                            aborted_at_chunk,
                        } => (triggers.clone(), *aborted_at_chunk),
                        _ => unreachable!("doom-loop branch requires DoomLoopDetected"),
                    };
                    completion.record_recovery_attempt(recovery_triggers, aborted_at_chunk);
                    append_recovery_context(&mut request, recovery_items);
                    // The reminder item changed the request: the cached carrier is stale.
                    request.invalidate_encoded();
                    tracing::warn!(
                        target: crate::sampling_log::TARGET,
                        reason = %error,
                        attempt = doom_retry_count,
                        max_retries = doom_max_retries,
                        outcome = "resampled_with_reminder",
                        "doom-loop recovery: retaining the failed response and retrying with guidance"
                    );
                    emit_retrying(
                        &event_tx,
                        &request_id,
                        doom_retry_count,
                        doom_max_retries,
                        &error,
                    );
                    if sleep_or_cancel(backoff, &cancel_token, doom_retry_count, &sampling_span)
                        .await
                    {
                        continue;
                    }
                    handle_cancellation(&event_tx, &request_id, &mut completion);
                    return (request_id, d_anchor);
                }
                if !apply_retry_decision(
                    &error,
                    &mut retry_count,
                    effective_max_retries,
                    &retry_policy,
                    &event_tx,
                    &request_id,
                    &mut request,
                    &mut client,
                    &config,
                    &cancel_token,
                    &mut completion,
                    &sampling_span,
                )
                .await
                {
                    return (request_id, d_anchor);
                }
            }
            AttemptOutcome::Cancelled => {
                handle_cancellation(&event_tx, &request_id, &mut completion);
                return (request_id, d_anchor);
            }
            AttemptOutcome::InitFailed { error } => {
                if !apply_retry_decision(
                    &error,
                    &mut retry_count,
                    effective_max_retries,
                    &retry_policy,
                    &event_tx,
                    &request_id,
                    &mut request,
                    &mut client,
                    &config,
                    &cancel_token,
                    &mut completion,
                    &sampling_span,
                )
                .await
                {
                    return (request_id, d_anchor);
                }
            }
        }
    }
}

/// Apply a [`RetryDecision`]. Returns `true` if the loop should continue, `false` if the request is finished (either fatal or emit-to-session).
/// Performs the side-effects of the decision: sleeping, rebuilding the client, stripping images, emitting the `Retrying` event.
#[allow(clippy::too_many_arguments)]
async fn apply_retry_decision(
    err: &SamplingError,
    retry_count: &mut u32,
    max_retries: u32,
    retry_policy: &RetryPolicy,
    event_tx: &mpsc::UnboundedSender<SamplingEvent>,
    request_id: &RequestId,
    request: &mut ConversationRequest,
    client: &mut SamplingClient,
    config: &SamplerConfig,
    cancel_token: &CancellationToken,
    completion: &mut CompletionState,
    parent: &tracing::Span,
) -> bool {
    let rate_limit_threshold = config
        .rate_limit_retry_threshold
        .unwrap_or(retry_policy.rate_limit_retry_threshold);
    // AFFINITY-POLICY-1 (apex-ayl.75): the gateway's 401 tags-config
    // fail-fast arrives as SamplingError::Auth (the client maps every 401 to
    // Auth), which classify_error's leading auth gate would terminate before
    // the model-bound arm is consulted. A message-keyed model-bound 401 is
    // recoverable — strip + retry-once-then-terminate — even though the wire
    // shape is auth-shaped, so the model-bound check runs first (mirror of
    // the HY placement inside classify_error: model-bound before the fatal
    // gates). For every non-model-bound error this is a no-op, and a genuine
    // credential 401 never matches the needle — it keeps the auth-gate
    // terminal path (key refresh).
    // XW-ENC-AFFINITY-1 (apex-mf6): the surgical SIG-ENC-BOUNDARY check runs
    // ABOVE the model-bound check (a strict subset of family 1): the
    // request's own ciphertext is boundary-incompatible, so the payload is
    // bulk-stripped (carriers excluded) with NO store write — the coarse
    // model-bound arm (store-persisting) must never see this class.
    let decision = if err.is_enc_boundary_error() {
        RetryDecision::StripEncryptedAndRetry
    } else if err.is_model_bound_history_error() {
        RetryDecision::RetryWithModelBoundStateStrip
    } else {
        classify_error(err, *retry_count, max_retries, rate_limit_threshold)
    };

    // Connection-reset / broken-pipe on body upload often means nginx rejected an oversized payload before responding 413
    // Strip images proactively before any retry of those errors so we don't burn budget re-uploading the same large body
    // A Fatal (budget exhausted) must not mutate the request or tell the user images were "left out of the retry"
    let will_retry = matches!(
        decision,
        RetryDecision::Retry { .. }
            | RetryDecision::RetryWithBackoff { .. }
            | RetryDecision::RetryWithClientRebuild { .. }
    );
    if will_retry && err.is_likely_body_rejected() {
        let stripped_urls = request.strip_images();
        if !stripped_urls.is_empty() {
            // The request changed: the cached carrier is stale.
            request.invalidate_encoded();
            tracing::warn!(
                stripped = stripped_urls.len(),
                "stripped {} image(s) before retry (likely nginx 413 via connection reset)",
                stripped_urls.len()
            );
            emit_images_stripped(
                event_tx,
                request_id,
                stripped_urls,
                StripReason::PayloadHeuristic,
            );
        }
    }

    match decision {
        RetryDecision::Retry { backoff } => {
            *retry_count += 1;
            emit_retrying(event_tx, request_id, *retry_count, max_retries, err);
            if sleep_or_cancel(backoff, cancel_token, *retry_count, parent).await {
                true
            } else {
                handle_cancellation(event_tx, request_id, completion);
                false
            }
        }
        RetryDecision::RetryWithBackoff { backoff, .. } => {
            *retry_count += 1;
            emit_retrying(event_tx, request_id, *retry_count, max_retries, err);
            if sleep_or_cancel(backoff, cancel_token, *retry_count, parent).await {
                true
            } else {
                handle_cancellation(event_tx, request_id, completion);
                false
            }
        }
        RetryDecision::RetryWithImageStrip => {
            let stripped_urls = request.strip_images();
            if stripped_urls.is_empty() {
                // Nothing left to strip; upgrade to fatal.
                let terminal_event_queued = emit_failed(event_tx, request_id, err);
                send_completion(completion, Err(clone_error(err)), terminal_event_queued);
                return false;
            }
            // The request changed: the cached carrier is stale.
            request.invalidate_encoded();
            let reason = strip_reason_for_image_error(err);
            tracing::warn!(
                stripped = stripped_urls.len(),
                reason = reason.as_ref(),
                error = %err,
                "stripped {} image(s) after an image-related error; retrying without them",
                stripped_urls.len()
            );
            emit_images_stripped(event_tx, request_id, stripped_urls, reason);
            *retry_count += 1;
            emit_retrying(event_tx, request_id, *retry_count, max_retries, err);
            true
        }
        RetryDecision::RetryWithClientRebuild { backoff } => {
            *retry_count += 1;
            emit_retrying(event_tx, request_id, *retry_count, max_retries, err);
            if !sleep_or_cancel(backoff, cancel_token, *retry_count, parent).await {
                handle_cancellation(event_tx, request_id, completion);
                return false;
            }

            // Rebuild client with HTTP/1.1 fallback to escape poisoned HTTP/2 connection pools
            let mut http1_config = config.clone();
            http1_config.force_http1 = true;
            match SamplingClient::new(http1_config) {
                Ok(fresh) => {
                    *client = fresh;
                    if request.native_history.as_ref().is_some_and(|native| {
                        native.context().requirement()
                            == xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::Selected
                    }) {
                        request.invalidate_encoded();
                    }
                    tracing::info!("rebuilt sampling client with HTTP/1.1 fallback for retry");
                }
                Err(rebuild_err) => {
                    tracing::warn!(
                        error = %rebuild_err,
                        "failed to rebuild HTTP/1.1 client for retry; reusing existing client"
                    );
                }
            }
            true
        }
        RetryDecision::RetryWithModelBoundStateStrip => {
            // Provenance: hyper-grok-build@45e984f3 packages/ai/xai-grok-sampler/src/actor/request_task.rs:413-436 :: fail-closed single-retry arm (adapted — ledger §CROSSWIRE-1)
            let stripped = request.strip_model_bound_state();
            if stripped == 0 {
                // The classifier matched but the request carries no removable
                // continuation state. Re-sending the same payload cannot help:
                // fail closed instead of burning a retry that would re-fail.
                let terminal_event_queued = emit_failed(event_tx, request_id, err);
                send_completion(completion, Err(clone_error(err)), terminal_event_queued);
                return false;
            }
            // The request changed: the cached carrier is stale.
            request.invalidate_encoded();
            *retry_count += 1;
            tracing::warn!(
                stripped,
                model = %config.model,
                "model-bound history rejected; retrying with portable transcript"
            );
            // XSWITCH-1 (apex-ayl.58): the consumer persists this strip to stored
            // history when the request terminals (house seam of ImagesStripped).
            emit_model_bound_stripped(event_tx, request_id, stripped);
            emit_retrying(
                event_tx,
                request_id,
                *retry_count,
                max_retries.max(*retry_count),
                err,
            );
            true
        }
        RetryDecision::StripEncryptedAndRetry => {
            // XW-ENC-AFFINITY-1 (apex-mf6, design §3.3): the request's OWN
            // ciphertext is boundary-incompatible (SIG-ENC-BOUNDARY 503/400)
            // — BULK-STRIP every reasoning item's encrypted_content
            // (carriers EXCLUDED — a stripped carrier payload is an
            // unrecoverable 400) and retry once. A mismatch means the
            // REQUEST's routing is wrong, so per-item selective strip would
            // just cascade. PAYLOAD-ONLY: no store write, NO
            // ModelBoundStateStripped event (that event makes the consumer
            // persist the strip to stored history — the store keeps
            // ciphertext + mint_tag; re-pinning recovers continuity).
            let stripped =
                xai_grok_sampling_types::strip_reasoning_encrypted_content(&mut request.items);
            if stripped == 0 {
                // Fail closed (the no-loop guard): nothing left to strip;
                // a second same-class rejection is unreachable by
                // construction, but if observed the turn fails with the
                // original error (never a retry that would re-fail).
                let terminal_event_queued = emit_failed(event_tx, request_id, err);
                send_completion(completion, Err(clone_error(err)), terminal_event_queued);
                return false;
            }
            // The request changed: the cached carrier is stale.
            request.invalidate_encoded();
            *retry_count += 1;
            tracing::warn!(
                stripped,
                model = %config.model,
                "SIG-ENC-BOUNDARY: bulk-stripped reasoning ciphertext (payload-only); retrying"
            );
            emit_retrying(
                event_tx,
                request_id,
                *retry_count,
                max_retries.max(*retry_count),
                err,
            );
            true
        }
        RetryDecision::EmitToSession(emitted_err) => {
            let terminal_event_queued = emit_failed(event_tx, request_id, &emitted_err);
            send_completion(completion, Err(emitted_err), terminal_event_queued);
            false
        }
        RetryDecision::Fatal(fatal_err) => {
            // Emit only on true budget exhaustion (hit the retry / rate-limit cap), mirroring `classify_error`'s Fatal conditions
            // A server `x-should-retry: false` or a non-retryable error is also Fatal but is not "exhausted"
            let next_attempt = *retry_count + 1;
            let server_said_stop = matches!(err.should_retry_header(), Some(false));
            let budget_exhausted = !server_said_stop
                && if err.is_rate_limited() {
                    next_attempt >= max_retries.min(rate_limit_threshold)
                } else {
                    err.is_retryable() && next_attempt >= max_retries
                };
            if budget_exhausted {
                let exhausted_span = tracing::info_span!(
                    "http.retries_exhausted",
                    total_attempts = next_attempt as i64,
                    model = %config.model,
                    error = %err,
                    status_code = tracing::field::Empty,
                );
                let status_code = match err {
                    SamplingError::Api { status, .. } => Some(status.as_u16()),
                    SamplingError::Http(e) => e.status().map(|s| s.as_u16()),
                    _ => None,
                };
                if let Some(status) = status_code {
                    exhausted_span.record("status_code", status as i64);
                }
                exhausted_span.in_scope(|| {});
            }
            let terminal_event_queued = emit_failed(event_tx, request_id, &fatal_err);
            send_completion(completion, Err(fatal_err), terminal_event_queued);
            false
        }
    }
}

async fn sleep_or_cancel(
    duration: Duration,
    cancel_token: &CancellationToken,
    attempt: u32,
    parent: &tracing::Span,
) -> bool {
    let _backoff = crate::span_timing::Region::from_span(tracing::info_span!(
        parent: parent,
        "sampling.retry_backoff",
        attempt = attempt as i64,
        backoff_ms = duration.as_millis() as i64,
    ));
    tokio::select! {
        biased;
        _ = cancel_token.cancelled() => false,
        _ = tokio::time::sleep(duration) => true,
    }
}

/// Run a single attempt: build the raw stream, drive it through the matching L2 transform, and forward all non-terminal events to `event_tx`.
/// `None` disarms the mid-stream abort and the terminal confidence check so the attempt completes and its response can be accepted.
#[allow(clippy::too_many_arguments)]
async fn run_one_attempt(
    client: &SamplingClient,
    request: ConversationRequest,
    request_id: RequestId,
    idle_timeout: Duration,
    event_tx: &mpsc::UnboundedSender<SamplingEvent>,
    cancel_token: &CancellationToken,
    doom_check: Option<xai_grok_sampling_types::DoomLoopRecoveryPolicy>,
    output_observed: Arc<AtomicBool>,
    d_anchor: &mut Option<MultiAgentModeAnchor>,
    native_capture: Option<
        xai_grok_sampling_types::conversation::native_search_history::NativeCaptureLease,
    >,
    native_ordinal: u64,
    native_mint_tag: Option<&str>,
) -> AttemptReport {
    let length_policy = request.length_policy;
    match client.api_backend() {
        ApiBackend::ChatCompletions => {
            let (raw, metadata) = match client.conversation_stream(request).await {
                Ok(pair) => pair,
                Err(e) => return AttemptOutcome::InitFailed { error: e }.into(),
            };
            let (teed, captured) = tee_errors(raw);
            let l2 = stream_chat_completions(teed, metadata, request_id.clone(), idle_timeout);
            drive_l2(
                l2,
                request_id,
                event_tx,
                cancel_token,
                captured,
                None,
                FailedResponseCapture::default(),
                output_observed,
                length_policy,
            )
            .await
            .into()
        }
        ApiBackend::Responses => {
            let (raw, metadata, doom_loop) = match client
                .conversation_stream_responses(request, d_anchor)
                .await
            {
                Ok(parts) => parts,
                Err(e) => return AttemptOutcome::InitFailed { error: e }.into(),
            };
            if doom_check.is_none()
                && let Some(collector) = &doom_loop
            {
                collector.disarm_abort();
            }
            let (teed, captured) = tee_errors(raw);
            // Only an armed attempt can replay its failed turn, so only an armed attempt pays for buffering it
            let failed_response = if doom_check.is_some() {
                FailedResponseCapture::armed()
            } else {
                FailedResponseCapture::default()
            };
            let l2 = stream_responses_tracked(
                teed,
                metadata,
                request_id.clone(),
                idle_timeout,
                doom_loop,
                Arc::clone(&output_observed),
                failed_response.clone(),
            );
            drive_l2(
                l2,
                request_id,
                event_tx,
                cancel_token,
                captured,
                doom_check,
                failed_response,
                output_observed,
                length_policy,
            )
            .await
            .into()
        }
        ApiBackend::Messages => {
            let Some(lease) = native_capture else {
                let (raw, metadata) = match client.conversation_stream_messages(request).await {
                    Ok(pair) => pair,
                    Err(e) => return AttemptOutcome::InitFailed { error: e }.into(),
                };
                let (teed, captured) = tee_errors(raw);
                let l2 = stream_messages(teed, metadata, request_id.clone(), idle_timeout);
                return drive_l2(
                    l2,
                    request_id,
                    event_tx,
                    cancel_token,
                    captured,
                    None,
                    FailedResponseCapture::default(),
                    output_observed,
                    length_policy,
                )
                .await
                .into();
            };
            use xai_grok_sampling_types::conversation::native_search_history::{
                NativeResponseStatus, NativeUnavailable,
            };
            let mut capture = crate::messages_continuation::AttemptCapture::passive(lease);
            let dispatch = Arc::new(AtomicBool::new(false));
            let started = std::time::Instant::now();
            let outcome = match client
                .conversation_stream_messages_frames(request, Some(dispatch.clone()))
                .await
            {
                Ok((raw, metadata)) => {
                    let (teed, captured) = tee_errors(raw);
                    let l2 = crate::stream::messages::stream_messages_tracked(
                        teed,
                        metadata,
                        request_id.clone(),
                        idle_timeout,
                        Some(&mut capture),
                    );
                    drive_l2(
                        l2,
                        request_id,
                        event_tx,
                        cancel_token,
                        captured,
                        None,
                        FailedResponseCapture::default(),
                        output_observed,
                        length_policy,
                    )
                    .await
                }
                Err(error) => AttemptOutcome::InitFailed { error },
            };
            let outcome =
                if capture.observed_pause() && !matches!(outcome, AttemptOutcome::Cancelled) {
                    AttemptOutcome::Failed {
                        error: SamplingError::incomplete_turn("pause_turn"),
                        doom_loop_signals: Vec::new(),
                        recovery_items: Vec::new(),
                    }
                } else {
                    outcome
                };
            let status = match &outcome {
                AttemptOutcome::Completed { .. } => NativeResponseStatus::Accepted,
                AttemptOutcome::Cancelled => {
                    NativeResponseStatus::PartialTerminal(NativeUnavailable::Cancelled)
                }
                AttemptOutcome::Empty { .. } => {
                    NativeResponseStatus::PartialTerminal(NativeUnavailable::Incomplete)
                }
                AttemptOutcome::Failed { .. } | AttemptOutcome::InitFailed { .. } => {
                    NativeResponseStatus::PartialTerminal(NativeUnavailable::Failed)
                }
            };
            let evidence = capture.seal_native(
                native_ordinal,
                status,
                dispatch.load(Ordering::SeqCst),
                u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                native_mint_tag,
            );
            AttemptReport { outcome, evidence }
        }
        ApiBackend::GenerateContent => {
            let model = client.generate_content_model(request.model.as_deref());
            let (raw, metadata) = match client.conversation_stream_generate_content(request).await {
                Ok(pair) => pair,
                Err(e) => return AttemptOutcome::InitFailed { error: e }.into(),
            };
            let (teed, captured) = tee_errors(raw);
            let l2 = stream_generate_content(teed, metadata, model, request_id.clone(), idle_timeout);
            drive_l2(
                l2,
                request_id,
                event_tx,
                cancel_token,
                captured,
                None,
                FailedResponseCapture::default(),
                output_observed,
                length_policy,
            )
            .await
            .into()
        }
        ApiBackend::Interactions => {
            let raw_model = client.generate_content_model(request.model.as_deref());
            let model = xai_grok_sampling_types::conversation::canonical_interactions_model_slug(
                &raw_model,
            )
            .into_owned();
            let (raw, metadata) = match client.conversation_stream_interactions(request).await {
                Ok(pair) => pair,
                Err(e) => return AttemptOutcome::InitFailed { error: e }.into(),
            };
            let (teed, captured) = tee_errors(raw);
            let l2 = stream_interactions(teed, metadata, model, request_id.clone(), idle_timeout);
            drive_l2(
                l2,
                request_id,
                event_tx,
                cancel_token,
                captured,
                None,
                FailedResponseCapture::default(),
                output_observed,
                length_policy,
            )
            .await
            .into()
        }
    }
}

/// Captured-error cell shared between the tee adapter and the per-request task.
type ErrorCell = Arc<Mutex<Option<SamplingError>>>;

/// Wrap a raw chunk stream so its first error is captured into a shared cell.
/// The wrapped stream still yields the original `Result<T, SamplingError>` items unchanged.
/// The L2 transform sees them and converts them to `SamplingErrorInfo` for events.
fn tee_errors<'a, T: Send + 'a>(
    raw: BoxStream<'a, SamplingResult<T>>,
) -> (BoxStream<'a, SamplingResult<T>>, ErrorCell) {
    let cell: ErrorCell = Arc::new(Mutex::new(None));
    let cell_clone = Arc::clone(&cell);
    let teed = raw
        .map(move |item| {
            if let Err(ref e) = item
                && let Ok(mut guard) = cell_clone.lock()
                && guard.is_none()
            {
                // Capture only the first error; subsequent errors on a torn-down stream are usually secondary effects of the same disconnect
                *guard = Some(clone_error(e));
            }
            item
        })
        .boxed();
    (teed, cell)
}

/// Drive an L2 event stream: forward non-terminal events to `event_tx` and watch `cancel_token`.
/// `doom_check`, when set, turns a completed response carrying confident doom-loop signals into a retryable failure.
#[allow(clippy::too_many_arguments)]
async fn drive_l2(
    l2: impl futures_util::Stream<Item = SamplingEvent>,
    request_id: RequestId,
    event_tx: &mpsc::UnboundedSender<SamplingEvent>,
    cancel_token: &CancellationToken,
    captured: ErrorCell,
    doom_check: Option<xai_grok_sampling_types::DoomLoopRecoveryPolicy>,
    failed_response: FailedResponseCapture,
    output_observed: Arc<AtomicBool>,
    length_policy: xai_grok_sampling_types::LengthPolicy,
) -> AttemptOutcome {
    let mut l2 = pin!(l2);
    let mut doom_loop_signals = Vec::new();
    let mut await_first_output_span = Some(tracing::info_span!("sampling.await_first_output"));
    loop {
        tokio::select! {
            biased;
            _ = cancel_token.cancelled() => {
                return AttemptOutcome::Cancelled;
            }
            next = l2.next() => match next {
                Some(SamplingEvent::Completed { response, metrics, .. }) => {
                    output_observed.store(true, Ordering::Relaxed);
                    await_first_output_span.take();
                    let mut all_triggers = Vec::new();
                    merge_signal_labels(
                        &mut all_triggers,
                        response.doom_loop_signals.iter().map(|signal| &signal.raw),
                    );
                    if !all_triggers.is_empty() {
                        let _ = event_tx.send(SamplingEvent::DoomLoopSignals {
                            request_id: request_id.clone(),
                            triggers: all_triggers.clone(),
                        });
                    }
                    // Doom outranks the truncation/empty classes: a confident loop poisons the attempt whatever else it looks like
                    if let Some(policy) = doom_check {
                        let triggers = policy.confident_triggers(&response.doom_loop_signals);
                        if !triggers.is_empty() {
                            return AttemptOutcome::Failed {
                                error: SamplingError::DoomLoopDetected {
                                    triggers,
                                    aborted_at_chunk: None,
                                },
                                doom_loop_signals: all_triggers,
                                recovery_items: failed_response.take_items(),
                            };
                        }
                    }
                    // Fail-vs-salvage is centralized in `apply_length_policy`; detector metadata survives a failing verdict
                    // A salvaged response has no empty reason, so it falls through to `Completed` below
                    let response =
                        match crate::client::apply_length_policy(length_policy, *response) {
                            Ok(response) => Box::new(response),
                            Err(error) => {
                                return AttemptOutcome::Failed {
                                    error,
                                    doom_loop_signals: all_triggers,
                                    recovery_items: Vec::new(),
                                };
                            }
                        };
                    // A content-filtered turn (Anthropic refusal, OpenAI
                    // content_filter stop reason) is legitimately content-less and
                    // deterministic — resampling it would retry-storm.
                    // A context-full turn (apex-ayl.49, m-1) is the same class: the
                    // prompt no longer fits, so resampling cannot help either.
                    // Without this extension the typed terminal inverts a pre-cut
                    // fail-fast into an `AttemptOutcome::Empty` retry storm and
                    // `force_compact` never arms.
                    let content_filtered = response.stop_reason
                        .is_some_and(|stop| matches!(
                            stop,
                            xai_grok_sampling_types::StopReason::ContentFilter
                                | xai_grok_sampling_types::StopReason::ContextWindowExceeded
                        ));
                    if !content_filtered && let Some(reason) = response.empty_reason() {
                        let context = build_empty_context(reason, &response);
                        return AttemptOutcome::Empty {
                            context,
                            doom_loop_signals: all_triggers,
                        };
                    }
                    return AttemptOutcome::Completed { response, metrics };
                }
                Some(SamplingEvent::Failed { error: info, .. }) => {
                    await_first_output_span.take();
                    let raw = captured
                        .lock()
                        .ok()
                        .and_then(|mut g| g.take());
                    let error = raw.unwrap_or_else(|| synthesize_from_info(&info));
                    let recovery_items = if matches!(error, SamplingError::DoomLoopDetected { .. }) {
                        failed_response.take_items()
                    } else {
                        Vec::new()
                    };
                    return AttemptOutcome::Failed {
                        error,
                        doom_loop_signals,
                        recovery_items,
                    };
                }
                Some(SamplingEvent::DoomLoopSignals { triggers, .. }) => {
                    merge_signal_labels(&mut doom_loop_signals, triggers.iter().cloned());
                    let _ = event_tx.send(SamplingEvent::DoomLoopSignals {
                        request_id: request_id.clone(),
                        triggers,
                    });
                }
                Some(other) => {
                    // Verdict on the client-executed discovery events (`ToolSearchCallReceived` /
                    // `ToolSearchCompleted`): both are listed in the `matches!` below, because
                    // each carries output.
                    // `ToolSearchCallReceived` derives from `rs::OutputItem::ToolSearchCall` at
                    // `stream/responses.rs:686`, `ToolSearchCompleted` from
                    // `rs::OutputItem::ToolSearchOutput` at `stream/responses.rs:713`, both inside
                    // the `ResponseStreamEvent::ResponseOutputItemDone` arm that
                    // `responses_event_has_meaningful_content` classifies `true`
                    // (`stream/responses.rs:111`). `responses_event_may_have_output` accepts
                    // that frame, so `stream_responses_tracked` sets the very flag this function
                    // was handed (`stream/responses.rs:392-393`; the `Arc::clone` that shares it
                    // is `request_task.rs:722`) before yielding anything derived from it, and the
                    // flag is already set when the derived event reaches this arm.
                    // An event that could reach this arm with the flag still clear needs its own
                    // entry here: one derived from a frame the predicate REJECTS —
                    // `ResponseStreamEvent::ResponseCreated` / `ResponseInProgress` /
                    // `ResponseQueued` at `stream/responses.rs:65-67`, or the `ResponseError` that
                    // `responses_event_may_have_output` excludes by name — or one emitted on a lane
                    // whose transform never holds `output_observed`: `stream_chat_completions`
                    // (`stream/chat_completions.rs:23`) and `stream_messages`
                    // (`stream/messages.rs:87`).
                    // The listing is what keeps `sampling.await_first_output` measuring first
                    // output on a stream whose only content is a discovery pair: with either
                    // variant absent the span runs to the attempt's end and its duration is
                    // overstated, never its lifetime (`Completed` takes the span at
                    // `request_task.rs:813`, `Failed` at `request_task.rs:876`). The shell counts
                    // the call event as the turn's first token — its
                    // `SamplingEvent::ToolSearchCallReceived` handler calls
                    // `record_turn_first_token`
                    // (`xai-grok-shell/src/session/acp_session_impl/sampling_events.rs:607`),
                    // where the `SamplingEvent::ToolSearchCompleted` handler
                    // (`sampling_events.rs:632`) sends only the card update.
                    if matches!(
                        other,
                        SamplingEvent::FirstToken { .. }
                            | SamplingEvent::ChannelToken { .. }
                            | SamplingEvent::ToolCallDelta { .. }
                            | SamplingEvent::BackendToolCallStarted { .. }
                            | SamplingEvent::BackendToolCallCompleted { .. }
                            | SamplingEvent::ToolSearchCallReceived { .. }
                            | SamplingEvent::ToolSearchCompleted { .. }
                            | SamplingEvent::MessagesToolSearchDisplay { .. }
                    ) {
                        output_observed.store(true, Ordering::Relaxed);
                        await_first_output_span.take();
                    }
                    let _ = event_tx.send(retag(other, &request_id));
                }
                None => {
                    // L2 streams always terminate with Completed or Failed
                    // Reaching None means the producer was dropped without termination; treat it as a synthetic transport error
                    return AttemptOutcome::Failed {
                        error: SamplingError::EventStreamError(
                            "stream dropped without terminal event".to_string(),
                        ),
                        doom_loop_signals,
                        recovery_items: Vec::new(),
                    };
                }
            }
        }
    }
}

/// Re-tag a forwarded event with the canonical request_id.
/// The L2 transform tags events with the id we passed in, so this is usually a no-op; keeping the helper makes the data-flow explicit.
fn retag(event: SamplingEvent, _request_id: &RequestId) -> SamplingEvent {
    event
}

/// Reconstruct a [`SamplingError`] from a [`SamplingErrorInfo`] when there is no captured raw error in the cell.
/// The L2 transform fires synthesised Failed events for idle timeouts, `ResponseFailed`, and server error events.
fn synthesize_from_info(info: &SamplingErrorInfo) -> SamplingError {
    match info.kind {
        SamplingErrorKind::IdleTimeout => SamplingError::IdleTimeout {
            elapsed_secs: info
                .message
                .split_whitespace()
                .find_map(|tok| tok.strip_suffix('s').and_then(|n| n.parse::<u64>().ok()))
                .unwrap_or(0),
        },
        SamplingErrorKind::Auth => SamplingError::Auth {
            message: info.message.clone(),
            credential: info.credential,
        },
        // Must stay Serialization: EventStreamError is retryable, and a response-parse failure is deterministic on retry
        // `info.message` is the variant's rendered Display, so rebuild via the constructor that owns the prefix-stripping
        SamplingErrorKind::Serialization => {
            SamplingError::serialization_from_rendered(&info.message)
        }
        SamplingErrorKind::Http => SamplingError::EventStreamError(info.message.clone()),
        SamplingErrorKind::Api | SamplingErrorKind::RateLimited => {
            let status = info
                .status_code
                .and_then(|c| reqwest::StatusCode::from_u16(c).ok())
                .unwrap_or(reqwest::StatusCode::INTERNAL_SERVER_ERROR);
            SamplingError::Api {
                status,
                message: info.message.clone(),
                model_metadata: info.model_metadata.clone(),
                retry_after_secs: info.retry_after_secs,
                should_retry: info.should_retry,
                error_code: info.error_code.clone(),
            }
        }
        SamplingErrorKind::EmptyResponse => {
            if let Some(ctx) = &info.empty_response_context {
                SamplingError::EmptyResponse {
                    context: ctx.clone(),
                }
            } else {
                SamplingError::EventStreamError(info.message.clone())
            }
        }
        SamplingErrorKind::MaxTokensTruncation => SamplingError::MaxTokensTruncation,
        SamplingErrorKind::IncompleteTurn => {
            SamplingError::incomplete_turn_from_rendered(&info.message)
        }
        SamplingErrorKind::DoomLoopDetected => SamplingError::DoomLoopDetected {
            triggers: info.doom_loop_triggers.clone().unwrap_or_default(),
            aborted_at_chunk: info.doom_loop_aborted_at_chunk,
        },
        // The typed pause_turn terminal must survive this round-trip as its
        // non-retryable variant (apex-ayl.49 N1): without a dedicated kind it
        // would rebuild as a generic `Api { 500 }`, pass `is_retryable()`, and
        // be re-sent as a transient 5xx — with a mock/fallback responder in
        // play the failure is then silently swallowed as a fresh completion.
        // `info.message` is the variant's rendered Display, so the control
        // name is parsed back out of it (house pattern, cf.
        // `serialization_from_rendered`).
        SamplingErrorKind::UnsupportedStopControl => SamplingError::UnsupportedStopControl {
            wire_reason: info
                .message
                .split('`')
                .nth(1)
                .unwrap_or("unknown")
                .to_owned(),
        },
    }
}

/// Build an [`EmptyResponseContext`] from a completed-but-empty response.
fn build_empty_context(
    reason: xai_grok_sampling_types::EmptyReason,
    response: &ConversationResponse,
) -> EmptyResponseContext {
    let had_reasoning = response
        .reasoning_items()
        .any(|r| !r.summary.is_empty() || r.content.is_some() || r.encrypted_content.is_some());
    let (content_len, tool_call_count, model, first_choice_seen) = match response.assistant() {
        Some(a) => (
            a.content.len(),
            a.tool_calls.len(),
            a.model_id.clone().unwrap_or_default(),
            // If model_id is set, the L2 saw at least one choice.
            a.model_id.is_some(),
        ),
        None => (0, 0, String::new(), false),
    };

    let finish_reason = response.stop_reason.map(|sr| sr.as_ref().to_owned());
    let (completion_tokens, reasoning_tokens, prompt_tokens) = response
        .usage
        .as_ref()
        .map(|u| {
            (
                Some(u.completion_tokens),
                Some(u.reasoning_tokens),
                Some(u.prompt_tokens),
            )
        })
        .unwrap_or((None, None, None));

    EmptyResponseContext {
        reason,
        had_reasoning,
        content_len,
        tool_call_count,
        finish_reason,
        completion_tokens,
        reasoning_tokens,
        prompt_tokens,
        model,
        first_choice_seen,
    }
}

fn emit_failed(
    event_tx: &mpsc::UnboundedSender<SamplingEvent>,
    request_id: &RequestId,
    err: &SamplingError,
) -> bool {
    let info = SamplingErrorInfo::from(err);
    event_tx
        .send(SamplingEvent::Failed {
            request_id: request_id.clone(),
            error: info,
        })
        .is_ok()
}

fn emit_retrying(
    event_tx: &mpsc::UnboundedSender<SamplingEvent>,
    request_id: &RequestId,
    attempt: u32,
    max_retries: u32,
    err: &SamplingError,
) {
    let info = SamplingErrorInfo::from(err);
    let _ = event_tx.send(SamplingEvent::Retrying {
        request_id: request_id.clone(),
        attempt,
        max_retries,
        kind: info.kind,
        reason: err.detail_with_causes(),
        doom_loop_triggers: info.doom_loop_triggers,
        doom_loop_aborted_at_chunk: info.doom_loop_aborted_at_chunk,
    });
}

/// Coded `invalid_image` is `ServerRejected` at any status, including a
/// synthesized Responses 500. Exhaustive so a new `SamplingError` variant
/// must pick a label instead of falling through.
fn strip_reason_for_image_error(err: &SamplingError) -> StripReason {
    match err {
        SamplingError::Api {
            error_code: Some(ApiErrorCode::InvalidImage),
            ..
        }
        | SamplingError::StreamError {
            code: Some(ApiErrorCode::InvalidImage),
            ..
        } => StripReason::ServerRejected,
        SamplingError::Api { .. }
        | SamplingError::StreamError { .. }
        | SamplingError::Auth { .. }
        | SamplingError::InvalidConfiguration(_)
        | SamplingError::MtlsConfiguration(_)
        | SamplingError::Http(_)
        | SamplingError::Serialization(_)
        | SamplingError::EventStreamError(_)
        | SamplingError::IdleTimeout { .. }
        | SamplingError::EmptyResponse { .. }
        | SamplingError::MaxTokensTruncation
        | SamplingError::DoomLoopDetected { .. }
        | SamplingError::RequestValidation(_)
        // Unsupported stop control (pause_turn) blames no image — the default label.
        | SamplingError::UnsupportedStopControl { .. }
        | SamplingError::IncompleteTurn { .. } => StripReason::PayloadHeuristic,
    }
}

fn emit_images_stripped(
    event_tx: &mpsc::UnboundedSender<SamplingEvent>,
    request_id: &RequestId,
    stripped_urls: Vec<std::sync::Arc<str>>,
    reason: StripReason,
) {
    let _ = event_tx.send(SamplingEvent::ImagesStripped {
        request_id: request_id.clone(),
        stripped_urls,
        reason,
    });
}

fn emit_model_bound_stripped(
    event_tx: &mpsc::UnboundedSender<SamplingEvent>,
    request_id: &RequestId,
    stripped: usize,
) {
    let _ = event_tx.send(SamplingEvent::ModelBoundStateStripped {
        request_id: request_id.clone(),
        stripped,
    });
}

fn handle_cancellation(
    event_tx: &mpsc::UnboundedSender<SamplingEvent>,
    request_id: &RequestId,
    completion: &mut CompletionState,
) {
    // No status code, no upstream API error: this is a client-side termination
    // Use kind=Api so consumers that switch on kind have a sensible default; the message clearly identifies it
    let info = SamplingErrorInfo {
        kind: SamplingErrorKind::Api,
        status_code: None,
        message: "request cancelled".to_string(),
        is_retryable: false,
        retry_after_secs: None,
        should_retry: None,
        error_code: None,
        model_metadata: None,
        empty_response_context: None,
        doom_loop_triggers: None,
        doom_loop_aborted_at_chunk: None,
        credential: SentCredential::Unknown,
    };
    let terminal_event_queued = event_tx
        .send(SamplingEvent::Failed {
            request_id: request_id.clone(),
            error: info,
        })
        .is_ok();
    send_completion(
        completion,
        Err(SamplingError::auth_unknown("request cancelled")),
        terminal_event_queued,
    );
}

fn send_completion(
    completion: &mut CompletionState,
    result: SamplingResultWithMetrics,
    terminal_event_queued: bool,
) {
    completion.send(result, terminal_event_queued);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_history_unfunded_init_failure_reports_capacity() {
        use xai_grok_sampling_types::conversation::native_search_history::*;
        let request_id = RequestId::random();
        let lease = NativeCaptureLease::issue(
            "r21e-init".into(),
            request_id.as_str().into(),
            1,
            1,
            NATIVE_CONTROL_BYTES,
        );
        lease.fund_generations(NATIVE_CONTROL_BYTES, 1).unwrap();
        let (events, mut received) = mpsc::unbounded_channel();
        let mut guard = NativeRequestGuard {
            request_id,
            lease: Some(lease.clone()),
            events,
            admitted: true,
            report_bytes: 0,
        };
        guard.init_failed(Some(1));
        guard.init_failed(Some(2));
        let observed: Vec<_> = std::iter::from_fn(|| received.try_recv().ok()).collect();
        assert_eq!(
            native_attempts(&observed).len(),
            1,
            "R21e: an unfunded pre-encode failure emits no second envelope"
        );
        assert_eq!(
            lease.reserve(0),
            Err(NativeUnavailable::Capacity),
            "R21e: refused pre-encode generation reports capture capacity unavailability"
        );
    }

    async fn assert_native_passive_tolerates(frames: Vec<serde_json::Value>, case: &str) {
        use xai_grok_sampling_types::conversation::native_search_history::*;
        let strict = matches!(
            case,
            "citations_delta"
                | "future_delta"
                | "future_event"
                | "future_block"
                | "web_search_tool_result"
        );
        let fault = frames
            .iter()
            .position(|frame| {
                frame["type"] == case
                    || frame["content_block"]["type"] == case
                    || frame["delta"]["type"] == case
            })
            .expect("AM14 named raw fault frame");
        assert!(matches!(fault, 1 | 2 | 6), "AM14 declared fault ordinal");
        let admitted = fault == 6;
        let expected_usage = frames[0]["message"]["usage"].as_object().unwrap().clone();
        let server = xai_grok_test_support::MockInferenceServer::start()
            .await
            .unwrap();
        for _ in 0..2 {
            server.enqueue_response(
                "/v1/messages",
                xai_grok_test_support::ScriptedResponse::sse(
                    frames
                        .iter()
                        .map(|frame| xai_grok_test_support::SseEvent::data(frame.to_string()))
                        .collect(),
                ),
            );
        }
        let config = SamplerConfig {
            base_url: server.url(),
            model: "test".into(),
            api_key: Some("test-key".into()),
            api_backend: ApiBackend::Messages,
            max_retries: Some(0),
            max_completion_tokens: Some(4096),
            ..Default::default()
        };
        let (events, mut received) = mpsc::unbounded_channel();
        let sampler = crate::actor::SamplerActor::spawn(
            config.clone(),
            RetryPolicy {
                max_retries: 0,
                ..Default::default()
            },
            events,
        );
        let request = ConversationRequest {
            items: vec![xai_grok_sampling_types::ConversationItem::user(
                "find the account",
            )],
            ..Default::default()
        };
        let ordinary = tokio::time::timeout(
            Duration::from_secs(30),
            sampler.submit_and_collect_with_config(
                RequestId::random(),
                request.clone(),
                config.clone(),
            ),
        )
        .await
        .unwrap()
        .result;
        let mut ordinary_events = Vec::new();
        while let Ok(event) = received.try_recv() {
            ordinary_events.push(event);
        }
        let id = RequestId::random();
        let lease = NativeCaptureLease::issue(
            "r17-tolerated".into(),
            id.as_str().into(),
            1,
            1,
            NATIVE_SOURCE_BYTES,
        );
        let captured = tokio::time::timeout(
            Duration::from_secs(30),
            sampler.submit_and_collect_with_native_capture(id, request, config, lease.clone()),
        )
        .await
        .unwrap();
        let mut observed = Vec::new();
        loop {
            let event = tokio::time::timeout(Duration::from_secs(5), received.recv())
                .await
                .unwrap()
                .unwrap();
            let end = matches!(
                &event,
                SamplingEvent::NativeAttemptEvidence {
                    evidence: NativeEvidenceEvent::End,
                    ..
                }
            );
            observed.push(event);
            if end {
                break;
            }
        }
        if strict {
            for result in [&ordinary, &captured.result] {
                let error = result
                    .as_ref()
                    .expect_err("AM14 strict unknown shape fails");
                assert!(matches!(error, SamplingError::Serialization(_)));
                assert!(!error.is_retryable());
            }
            let visible = |events: &[SamplingEvent]| {
                events.iter().filter_map(|event| match event {
                SamplingEvent::FirstToken { .. } => Some(serde_json::json!({"first_token":true})),
                SamplingEvent::ChannelToken { channel, text, chunk_index, .. } =>
                    Some(serde_json::json!({"channel":channel,"text":text,"chunk_index":chunk_index})),
                SamplingEvent::ToolCallDelta { tool_index, id, name, arguments_delta, .. } =>
                    Some(serde_json::json!({"tool_index":tool_index,"id":id,"name":name,"arguments_delta":arguments_delta})),
                SamplingEvent::ResponseStarted { message_id, model, input_tokens,
                    cache_read_input_tokens, cache_creation_input_tokens, .. } =>
                    Some(serde_json::json!({"message_id":message_id,"model":model,"input_tokens":input_tokens,
                        "cache_read_input_tokens":cache_read_input_tokens,"cache_creation_input_tokens":cache_creation_input_tokens})),
                SamplingEvent::ReasoningCompleted { signature, .. } => Some(serde_json::json!({"signature":signature})),
                SamplingEvent::MessagesToolSearchDisplay { item, .. } => Some(serde_json::json!({"discovery":item.raw()})),
                SamplingEvent::Failed { error, .. } => Some(serde_json::json!({"failed":error})),
                SamplingEvent::Completed { .. } => Some(serde_json::json!({"completed":true})),
                _ => None,
            }).collect::<Vec<_>>()
            };
            assert_eq!(
                visible(&observed),
                visible(&ordinary_events),
                "AM14 ordinary prefix and error unchanged"
            );
            for events in [&ordinary_events, &observed] {
                let failures: Vec<_> = events
                    .iter()
                    .filter_map(|event| match event {
                        SamplingEvent::Failed { error, .. } => Some(error),
                        _ => None,
                    })
                    .collect();
                assert_eq!(failures.len(), 1);
                assert_eq!(
                    failures[0].kind,
                    crate::events::SamplingErrorKind::Serialization
                );
                assert!(!failures[0].is_retryable);
                assert!(!events.iter().any(|event| matches!(
                    event,
                    SamplingEvent::Completed { .. } | SamplingEvent::Retrying { .. }
                )));
            }
            let attempts = native_attempts(&observed);
            assert_eq!(attempts.len(), 1);
            let attempt = attempts[0];
            assert_eq!(
                attempt.admitted, admitted,
                "AM14 admission follows the consumed prefix"
            );
            assert!(!attempt.stream_complete);
            assert_eq!(
                attempt.status,
                NativeResponseStatus::PartialTerminal(NativeUnavailable::Failed)
            );
            assert!(attempt.view_roles.is_empty() && attempt.view_digests.is_empty());
            if admitted {
                assert!(
                    attempt
                        .blocks
                        .iter()
                        .map(|block| serde_json::from_str::<serde_json::Value>(&block.raw).unwrap())
                        .collect::<Vec<_>>()
                        == vec![
                            serde_json::json!({"type":"text","text":"before"}),
                            serde_json::json!({"type":"server_tool_use","id":"srvtoolu_repeat",
                        "name":"tool_search_tool_regex","input":{"query":"account"}})
                        ],
                    "AM14 post-native failure retains the exact safe prefix"
                );
            } else {
                assert!(
                    attempt.blocks.is_empty(),
                    "AM14 unseen native frame cannot force admission"
                );
            }
            assert_eq!(attempt.http_dispatches, 1);
            assert_eq!(attempt.usage["input_tokens"], 10);
            assert_eq!(attempt.usage["output_tokens"], 0);
            assert_eq!(
                attempt.usage,
                expected_usage
                    .into_iter()
                    .collect::<std::collections::BTreeMap<_, _>>(),
                "AM14 exact start usage; unseen terminal counters are not observed"
            );
            let metadata = serde_json::to_value(&attempt.messages_metadata).unwrap();
            assert_eq!(
                metadata["Observed"]["observations"]
                    .as_array()
                    .unwrap()
                    .len(),
                1
            );
            assert!(metadata["Observed"]["coverage"].get("Partial").is_some());
            let evidence = observed
                .iter()
                .position(|event| {
                    matches!(
                        event,
                        SamplingEvent::NativeAttemptEvidence {
                            evidence: NativeEvidenceEvent::Attempt(_),
                            ..
                        }
                    )
                })
                .unwrap();
            let terminal = observed
                .iter()
                .position(|event| matches!(event, SamplingEvent::Failed { .. }))
                .unwrap();
            let end = observed
                .iter()
                .position(|event| {
                    matches!(
                        event,
                        SamplingEvent::NativeAttemptEvidence {
                            evidence: NativeEvidenceEvent::End,
                            ..
                        }
                    )
                })
                .unwrap();
            assert!(evidence < terminal && terminal < end);
            assert_eq!(server.messages_request_count(), 2);
            return;
        }
        let ordinary = ordinary.expect("D3 unleased control completes").0;
        assert!(
            captured.result.is_ok(),
            "R16 Opus-F1: passive capture must preserve D3 completion for {case}; error={:?}",
            captured.result.as_ref().err()
        );
        let tracked = captured.result.unwrap().0;
        let output = |response: &ConversationResponse| {
            serde_json::json!({
                "items": response.items, "usage": response.usage, "stop_reason": response.stop_reason,
                "message_id": response.message_id, "raw_stop_reason": response.raw_stop_reason,
                "stop_message": response.stop_message, "stop_sequence": response.stop_sequence,
                "cost_usd_ticks": response.cost_usd_ticks, "message_chunks_emitted": response.message_chunks_emitted,
            })
        };
        assert_eq!(
            output(&tracked),
            output(&ordinary),
            "R16 Opus-F1: ordinary output is unchanged for {case}"
        );
        assert_eq!(server.messages_request_count(), 2);
        assert_eq!(
            observed
                .iter()
                .filter(|event| matches!(event, SamplingEvent::Completed { .. }))
                .count(),
            1
        );
        assert!(!observed.iter().any(|event| matches!(
            event,
            SamplingEvent::Failed { .. } | SamplingEvent::Retrying { .. }
        )));
        let attempts = native_attempts(&observed);
        assert_eq!(
            attempts.len(),
            1,
            "R19: unknown input retains a sealed partial envelope for {case}"
        );
        let attempt = attempts[0];
        assert!(attempt.admitted && !attempt.stream_complete);
        assert_eq!(
            attempt.status,
            NativeResponseStatus::PartialTerminal(NativeUnavailable::Fidelity)
        );
        assert!(attempt.view_roles.is_empty() && attempt.view_digests.is_empty());
        assert_eq!(attempt.http_dispatches, 1);
        assert_eq!(attempt.usage["input_tokens"], 10);
        assert_eq!(attempt.usage["output_tokens"], 5);
        assert_eq!(attempt.usage["cache_creation_input_tokens"], 0);
    }

    #[tokio::test]
    async fn native_history_passive_unknown_blocks_preserve_pin() {
        use serde_json::json;
        for kind in ["future_block", "web_search_tool_result"] {
            for position in [1, 6] {
                let mut frames = native_fixture_frames(NativeFixtureEnd::Complete);
                frames.splice(position..position, [
                    json!({"type":"content_block_start","index":9,"content_block":{"type":kind,"tool_use_id":"srvtoolu_web","content":[]}}),
                    json!({"type":"content_block_stop","index":9}),
                ]);
                assert_native_passive_tolerates(frames, kind).await;
            }
        }
    }

    #[tokio::test]
    async fn native_history_passive_unknown_stop_preserves_pin() {
        use xai_grok_sampling_types::conversation::native_search_history::*;
        let mut frames = native_fixture_frames(NativeFixtureEnd::Complete);
        frames[6]["delta"]["stop_reason"] = serde_json::json!("future_stop");
        let server = xai_grok_test_support::MockInferenceServer::start()
            .await
            .unwrap();
        for _ in 0..2 {
            server.enqueue_response(
                "/v1/messages",
                xai_grok_test_support::ScriptedResponse::sse(
                    frames
                        .iter()
                        .map(|frame| xai_grok_test_support::SseEvent::data(frame.to_string()))
                        .collect(),
                ),
            );
        }
        let config = SamplerConfig {
            base_url: server.url(),
            model: "test".into(),
            api_key: Some("test-key".into()),
            api_backend: ApiBackend::Messages,
            max_retries: Some(0),
            max_completion_tokens: Some(4096),
            ..Default::default()
        };
        let (events, mut received) = mpsc::unbounded_channel();
        let sampler = crate::actor::SamplerActor::spawn(
            config.clone(),
            RetryPolicy {
                max_retries: 0,
                ..Default::default()
            },
            events,
        );
        let request = ConversationRequest {
            items: vec![xai_grok_sampling_types::ConversationItem::user(
                "find the account",
            )],
            ..Default::default()
        };
        let ordinary = tokio::time::timeout(
            Duration::from_secs(30),
            sampler.submit_and_collect_with_config(
                RequestId::random(),
                request.clone(),
                config.clone(),
            ),
        )
        .await
        .unwrap();
        let base_error = ordinary.result.unwrap_err();
        assert!(base_error.to_string().contains("stop_reason_unknown"));
        assert!(base_error.to_string().contains("future_stop"));
        while received.try_recv().is_ok() {}
        let id = RequestId::random();
        let lease = NativeCaptureLease::issue(
            "r18-unknown-stop".into(),
            id.as_str().into(),
            1,
            1,
            NATIVE_SOURCE_BYTES,
        );
        let captured = tokio::time::timeout(
            Duration::from_secs(30),
            sampler.submit_and_collect_with_native_capture(id, request, config, lease.clone()),
        )
        .await
        .unwrap();
        let captured_error = captured
            .result
            .expect_err("unknown terminal stop cannot become completion");
        assert_eq!(
            serde_json::to_value(SamplingErrorInfo::from(&captured_error)).unwrap(),
            serde_json::to_value(SamplingErrorInfo::from(&base_error)).unwrap(),
            "R18 Opus-F1: passive capture must preserve the base stop_reason_unknown failure"
        );
        let mut observed = Vec::new();
        loop {
            let event = tokio::time::timeout(Duration::from_secs(5), received.recv())
                .await
                .unwrap()
                .unwrap();
            let end = matches!(
                &event,
                SamplingEvent::NativeAttemptEvidence {
                    evidence: NativeEvidenceEvent::End,
                    ..
                }
            );
            observed.push(event);
            if end {
                break;
            }
        }
        assert_eq!(server.messages_request_count(), 2);
        assert_eq!(
            observed
                .iter()
                .filter(|event| matches!(event, SamplingEvent::Failed { .. }))
                .count(),
            1
        );
        assert!(!observed.iter().any(|event| matches!(
            event,
            SamplingEvent::Completed { .. } | SamplingEvent::Retrying { .. }
        )));
        let attempts = native_attempts(&observed);
        assert_eq!(
            attempts.len(),
            1,
            "R19: unknown terminal stop retains a sealed partial envelope"
        );
        let attempt = attempts[0];
        assert!(attempt.admitted && !attempt.stream_complete);
        assert_eq!(
            attempt.status,
            NativeResponseStatus::PartialTerminal(NativeUnavailable::Fidelity)
        );
        assert!(attempt.view_roles.is_empty() && attempt.view_digests.is_empty());
        assert_eq!(attempt.source_stop_reason.as_deref(), Some("future_stop"));
        assert_eq!(attempt.http_dispatches, 1);
        assert_eq!(attempt.usage["input_tokens"], 10);
        assert_eq!(attempt.usage["output_tokens"], 5);
    }

    #[tokio::test]
    async fn native_history_passive_unknown_event_preserves_pin() {
        for position in [1, 6] {
            let mut frames = native_fixture_frames(NativeFixtureEnd::Complete);
            frames.insert(
                position,
                serde_json::json!({"type":"future_event","value":"liveness"}),
            );
            assert_native_passive_tolerates(frames, "future_event").await;
        }
    }

    #[tokio::test]
    async fn native_history_passive_unknown_delta_preserves_pin() {
        for kind in ["citations_delta", "future_delta"] {
            let mut frames = native_fixture_frames(NativeFixtureEnd::Complete);
            frames.insert(2, serde_json::json!({"type":"content_block_delta","index":0,"delta":{"type":kind,"citation":{"type":"web_search_result_location","url":"https://example.invalid/evidence"}}}));
            assert_native_passive_tolerates(frames, kind).await;
        }
    }

    #[tokio::test]
    async fn native_history_passive_capacity_keeps_pin_terminal() {
        use serde_json::json;
        use xai_grok_sampling_types::conversation::native_search_history::*;
        let mut frames = native_fixture_frames(NativeFixtureEnd::Complete);
        frames.splice(6..6, [
            json!({"type":"content_block_start","index":2,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":2,"delta":{"type":"text_delta","text":"x".repeat((NATIVE_BLOCK_BYTES - 2) as usize)}}),
            json!({"type":"content_block_stop","index":2}),
        ]);
        let reply = xai_grok_test_support::ScriptedResponse::sse(
            frames
                .into_iter()
                .map(|frame| xai_grok_test_support::SseEvent::data(frame.to_string()))
                .collect(),
        );
        let (result, events, requests) = run_native_fixture(vec![reply], 0).await;
        assert!(
            result.result.is_ok(),
            "R5: passive capacity exhaustion must not terminate ordinary PIN output"
        );
        assert_eq!(requests, 1);
        let attempts = native_attempts(&events);
        assert_eq!(
            attempts.len(),
            1,
            "capacity loss must retain a bounded unavailable record"
        );
        assert_eq!(
            attempts[0].status,
            NativeResponseStatus::PartialTerminal(NativeUnavailable::Capacity)
        );
        assert_eq!(
            attempts[0].usage["output_tokens"], 5,
            "R6: usage observation continues after content exhaustion"
        );
        assert!(
            attempts[0]
                .blocks
                .iter()
                .all(|block| block.raw.len() as u64 <= NATIVE_BLOCK_BYTES)
        );
        assert!(
            attempts[0]
                .blocks
                .iter()
                .any(|block| matches!(block.state, NativeBlockState::Unavailable(_)))
        );
    }

    #[tokio::test]
    async fn native_history_close_reserves_before_materialization() {
        use serde_json::json;
        use xai_grok_sampling_types::conversation::native_search_history::*;
        let start = native_fixture_frames(NativeFixtureEnd::Complete)[0].clone();
        let block = json!({"type":"server_tool_use","id":"srvtoolu_close","name":"tool_search_tool_regex","input":{}});
        let input = json!({"query":"close reservation"});
        let partial = input.to_string();
        let frames = vec![
            start,
            json!({"type":"content_block_start","index":0,"content_block":block}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":partial}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"content_block_start","index":1,"content_block":{"type":"text","text":"complete"}}),
            json!({"type":"content_block_stop","index":1}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":5}}),
            json!({"type":"message_stop"}),
        ];
        // Include envelope, checkpoint metadata and terminal/usage reservations.
        let lease = NativeCaptureLease::issue(
            "native-sampler-fixture".into(),
            RequestId::random().as_str().into(),
            1,
            1,
            NATIVE_SOURCE_BYTES,
        );
        let mut capture = crate::messages_continuation::AttemptCapture::passive(lease.clone());
        for frame in frames.iter().take(3) {
            capture
                .observe(&crate::client::parse_messages_stream_event(&frame.to_string()).unwrap())
                .unwrap();
        }
        let before_close = lease.charged().unwrap();
        let materialized = (input.to_string().len() * 2) as u64;
        let remaining = before_close + materialized - 1;
        let reply = xai_grok_test_support::ScriptedResponse::sse(
            frames
                .into_iter()
                .map(|frame| xai_grok_test_support::SseEvent::data(frame.to_string()))
                .collect(),
        );
        let (result, events, requests) =
            run_native_fixture_precharged(vec![reply], 0, NATIVE_SOURCE_BYTES - remaining).await;
        assert!(
            result.result.is_ok(),
            "close-time native exhaustion preserves PIN completion"
        );
        assert_eq!(requests, 1);
        let attempts = native_attempts(&events);
        assert_eq!(attempts.len(), 1);
        assert_eq!(
            attempts[0].status,
            NativeResponseStatus::PartialTerminal(NativeUnavailable::Capacity)
        );
        assert_eq!(
            attempts[0].blocks[0].state,
            NativeBlockState::Unavailable(NativeUnavailable::Capacity)
        );
        let kept: serde_json::Value = serde_json::from_str(&attempts[0].blocks[0].raw).unwrap();
        assert_eq!(
            kept["input"],
            json!({}),
            "N01 must reserve before replacing the accepted start object"
        );
    }

    #[tokio::test]
    async fn native_history_pre_http_failure_has_no_dispatch() {
        use xai_grok_sampling_types::conversation::native_search_history::*;
        let server = xai_grok_test_support::MockInferenceServer::start()
            .await
            .unwrap();
        let config = SamplerConfig {
            base_url: server.url(),
            model: "test".into(),
            api_key: Some("test-key".into()),
            api_backend: ApiBackend::Messages,
            max_retries: Some(0),
            max_completion_tokens: Some(4096),
            ..Default::default()
        };
        let (tx, mut rx) = mpsc::unbounded_channel();
        let sampler = crate::actor::SamplerActor::spawn(
            config.clone(),
            RetryPolicy {
                max_retries: 0,
                ..Default::default()
            },
            tx,
        );
        let id = RequestId::random();
        let lease = NativeCaptureLease::issue(
            "pre-http-fixture".into(),
            id.as_str().into(),
            1,
            1,
            NATIVE_SOURCE_BYTES,
        );
        let request = ConversationRequest {
            items: vec![xai_grok_sampling_types::ConversationItem::user("x".repeat(
                xai_grok_sampling_types::request_validation::MAX_ENCODED_MESSAGES_REQUEST_BYTES
                    as usize
                    + 1,
            ))],
            ..Default::default()
        };
        let result = sampler
            .submit_and_collect_with_native_capture(id, request, config, lease)
            .await;
        assert!(matches!(
            result.result,
            Err(SamplingError::RequestValidation(xai_grok_sampling_types::request_validation::RequestValidationError::EncodedBodyTooLarge { .. }))
        ));
        assert_eq!(server.messages_request_count(), 0);
        let mut evidence = Vec::new();
        loop {
            let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .unwrap()
                .unwrap();
            match event {
                SamplingEvent::NativeAttemptEvidence {
                    evidence: NativeEvidenceEvent::Attempt(attempt),
                    ..
                } => evidence.push(attempt),
                SamplingEvent::NativeAttemptEvidence {
                    evidence: NativeEvidenceEvent::End,
                    ..
                } => break,
                _ => {}
            }
        }
        assert_eq!(evidence.len(), 1);
        assert_eq!(evidence[0].http_dispatches, 0);
        assert!(!evidence[0].response_started);
        assert!(
            evidence[0].provider_response_id.is_none()
                && evidence[0].usage.is_empty()
                && evidence[0].blocks.is_empty()
        );
    }

    #[derive(Clone, Copy)]
    enum NativeFixtureEnd {
        Complete,
        Failed,
        Disconnected,
        Pause,
    }

    fn native_fixture_frames(end: NativeFixtureEnd) -> Vec<serde_json::Value> {
        use serde_json::json;
        let mut frames = vec![
            json!({"type":"message_start","message":{"id":"msg_repeat","type":"message","role":"assistant","model":"test","content":[],"stop_reason":null,
                "usage":{"input_tokens":10,"output_tokens":0,"cache_creation_input_tokens":0,"cache_read_input_tokens":3,"cache_creation":{"ephemeral_5m_input_tokens":0,"ephemeral_1h_input_tokens":0}}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":"before"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"content_block_start","index":1,"content_block":{"type":"server_tool_use","id":"srvtoolu_repeat","name":"tool_search_tool_regex","input":{}}}),
            json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"query\":\"account\"}"}}),
            json!({"type":"content_block_stop","index":1}),
        ];
        match end {
            NativeFixtureEnd::Complete | NativeFixtureEnd::Pause => {
                frames.push(json!({"type":"message_delta","delta":{"stop_reason":if matches!(end, NativeFixtureEnd::Pause) { "pause_turn" } else { "end_turn" }},
                    "usage":{"input_tokens":10,"output_tokens":5,"thinking_tokens":0,"cache_read_input_tokens":3}}));
                frames.push(json!({"type":"message_stop"}));
            }
            NativeFixtureEnd::Failed => frames.push(json!({"type":"error","error":{"type":"invalid_request_error","message":"native fixture failure"}})),
            NativeFixtureEnd::Disconnected => {}
        }
        frames
    }

    async fn run_native_fixture(
        replies: Vec<xai_grok_test_support::ScriptedResponse>,
        retries: u32,
    ) -> (
        crate::handle::CollectedSamplingResult,
        Vec<SamplingEvent>,
        usize,
    ) {
        run_native_fixture_precharged(replies, retries, 0).await
    }

    async fn run_native_fixture_precharged(
        replies: Vec<xai_grok_test_support::ScriptedResponse>,
        retries: u32,
        precharge: u64,
    ) -> (
        crate::handle::CollectedSamplingResult,
        Vec<SamplingEvent>,
        usize,
    ) {
        let server = xai_grok_test_support::MockInferenceServer::start()
            .await
            .unwrap();
        for reply in replies {
            server.enqueue_response("/v1/messages", reply);
        }
        let config = SamplerConfig {
            base_url: server.url(),
            model: "test".into(),
            api_key: Some("test-key".into()),
            api_backend: ApiBackend::Messages,
            max_retries: Some(retries),
            max_completion_tokens: Some(4096),
            ..Default::default()
        };
        let (events, mut received) = mpsc::unbounded_channel();
        let sampler = crate::actor::SamplerActor::spawn(
            config.clone(),
            RetryPolicy {
                max_retries: retries,
                retry_only_before_output: false,
                ..Default::default()
            },
            events,
        );
        let request_id = RequestId::random();
        let lease =
            xai_grok_sampling_types::conversation::native_search_history::NativeCaptureLease::issue(
                "native-sampler-fixture".into(),
                request_id.as_str().into(),
                1,
                1,
                xai_grok_sampling_types::conversation::native_search_history::NATIVE_SOURCE_BYTES,
            );
        lease.reserve(precharge).unwrap();
        let request = ConversationRequest {
            items: vec![xai_grok_sampling_types::ConversationItem::user(
                "find the account",
            )],
            ..Default::default()
        };
        let result = tokio::time::timeout(
            Duration::from_secs(30),
            sampler.submit_and_collect_with_native_capture(request_id, request, config, lease),
        )
        .await
        .unwrap();
        // The task enqueues its end control before returning to the actor's JoinSet.
        let mut captured = Vec::new();
        loop {
            let event = tokio::time::timeout(Duration::from_secs(5), received.recv())
                .await
                .unwrap()
                .unwrap();
            let end = matches!(&event, SamplingEvent::NativeAttemptEvidence {
                evidence: xai_grok_sampling_types::conversation::native_search_history::NativeEvidenceEvent::End, ..
            });
            captured.push(event);
            if end {
                break;
            }
        }
        (result, captured, server.messages_request_count())
    }

    fn native_script(end: NativeFixtureEnd) -> xai_grok_test_support::ScriptedResponse {
        xai_grok_test_support::ScriptedResponse::sse(
            native_fixture_frames(end)
                .into_iter()
                .map(|value| xai_grok_test_support::SseEvent::data(value.to_string()))
                .collect(),
        )
    }

    fn native_attempts(
        events: &[SamplingEvent],
    ) -> Vec<&xai_grok_sampling_types::conversation::native_search_history::NativeAttemptEvidence>
    {
        events.iter().filter_map(|event| match event {
            SamplingEvent::NativeAttemptEvidence { evidence: xai_grok_sampling_types::conversation::native_search_history::NativeEvidenceEvent::Attempt(attempt), .. } => Some(attempt.as_ref()),
            _ => None,
        }).collect()
    }

    #[tokio::test]
    async fn native_history_capture_handoff_retains_usage_once() {
        let (result, events, requests) =
            run_native_fixture(vec![native_script(NativeFixtureEnd::Complete)], 0).await;
        let (response, metrics) = result.result.unwrap();
        assert_eq!(requests, 1);
        assert_eq!(metrics.attempts, 1);
        assert_eq!(response.usage.unwrap().completion_tokens, 5);
        let attempts = native_attempts(&events);
        assert_eq!(
            attempts.len(),
            1,
            "one native occurrence per actual completed attempt"
        );
        let attempt = attempts[0];
        assert_eq!(attempt.attempt, 1);
        assert_eq!(attempt.http_dispatches, 1);
        assert_eq!(attempt.usage["input_tokens"], 10);
        assert_eq!(attempt.usage["output_tokens"], 5);
        assert_eq!(attempt.usage["cache_creation_input_tokens"], 0);
        assert_eq!(attempt.usage["thinking_tokens"], 0);
        assert!(attempt.stream_complete && attempt.admitted);
        assert_eq!(attempt.blocks.len(), 2);
        let raw: serde_json::Value = serde_json::from_str(&attempt.blocks[1].raw).unwrap();
        assert_eq!(raw["input"], serde_json::json!({"query":"account"}));
    }

    #[tokio::test]
    async fn native_history_failed_attempt_preserves_terminal_and_usage() {
        for end in [NativeFixtureEnd::Failed, NativeFixtureEnd::Disconnected] {
            let (result, events, requests) = run_native_fixture(vec![native_script(end)], 0).await;
            assert!(result.result.is_err());
            assert_eq!(requests, 1);
            let attempts = native_attempts(&events);
            assert_eq!(
                attempts.len(),
                1,
                "failed attempt evidence must precede the unchanged failure"
            );
            assert_eq!(attempts[0].usage["input_tokens"], 10);
            assert_eq!(attempts[0].usage["output_tokens"], 0);
            assert_eq!(attempts[0].usage["cache_creation_input_tokens"], 0);
            assert_eq!(attempts[0].http_dispatches, 1);
            assert!(matches!(attempts[0].status, xai_grok_sampling_types::conversation::native_search_history::NativeResponseStatus::PartialTerminal(_)));
            assert!(!attempts[0].stream_complete);
            let evidence_index = events.iter().position(|e| matches!(e, SamplingEvent::NativeAttemptEvidence { evidence: xai_grok_sampling_types::conversation::native_search_history::NativeEvidenceEvent::Attempt(_), .. })).unwrap();
            let failure_index = events
                .iter()
                .position(|e| matches!(e, SamplingEvent::Failed { .. }))
                .unwrap();
            assert!(evidence_index < failure_index);
            assert!(
                !events
                    .iter()
                    .any(|e| matches!(e, SamplingEvent::Completed { .. }))
            );
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn native_history_retry_preserves_distinct_attempts() {
        let _retry_env = xai_grok_test_support::EnvGuard::unset("GROK_MAX_RETRIES");
        for last in [NativeFixtureEnd::Complete, NativeFixtureEnd::Failed] {
            let (result, events, requests) = run_native_fixture(
                vec![native_script(NativeFixtureEnd::Failed), native_script(last)],
                2,
            )
            .await;
            assert_eq!(requests, 2);
            assert_eq!(
                result.result.is_ok(),
                matches!(last, NativeFixtureEnd::Complete)
            );
            let attempts = native_attempts(&events);
            assert_eq!(attempts.len(), 2);
            assert_eq!(
                attempts.iter().map(|a| a.attempt).collect::<Vec<_>>(),
                vec![1, 2]
            );
            assert_eq!(attempts.iter().map(|a| a.http_dispatches).sum::<u64>(), 2);
            assert_eq!(
                attempts[0].provider_response_id,
                attempts[1].provider_response_id
            );
            assert_eq!(attempts[0].usage["output_tokens"], 0);
            assert_eq!(
                attempts[1].usage["output_tokens"],
                if matches!(last, NativeFixtureEnd::Complete) {
                    5
                } else {
                    0
                }
            );
            assert_eq!(
                events
                    .iter()
                    .filter(|e| matches!(e, SamplingEvent::Completed { .. }))
                    .count(),
                usize::from(matches!(last, NativeFixtureEnd::Complete))
            );
        }
    }

    fn native_history_parent_pause_frames() -> Vec<serde_json::Value> {
        serde_json::json!([{"type": "message_start", "message": {"id": "msg_1", "type": "message", "role": "assistant", "content": [], "model": "messages-compatible-model", "stop_reason": null, "usage": {"input_tokens": 10, "output_tokens": 0}}}, {"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}, {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "partial answer"}}, {"type": "content_block_stop", "index": 0}, {"type": "message_delta", "delta": {"stop_reason": "pause_turn"}, "usage": {"output_tokens": 5, "input_tokens": 10}}, {"type": "message_stop"}]).as_array().unwrap().clone()
    }

    #[tokio::test]
    async fn native_history_capture_preserves_pause_turn_failure() {
        let reply = xai_grok_test_support::ScriptedResponse::sse(
            native_history_parent_pause_frames()
                .into_iter()
                .map(|frame| xai_grok_test_support::SseEvent::data(frame.to_string()))
                .collect(),
        );
        let (result, events, requests) = run_native_fixture(vec![reply], 2).await;
        assert_eq!(requests, 1);
        assert!(matches!(
            result.result,
            Err(SamplingError::IncompleteTurn { .. })
        ));
        let failures: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                SamplingEvent::Failed { error, .. } => Some(error),
                _ => None,
            })
            .collect();
        assert_eq!(failures.len(), 1);
        let expected = SamplingErrorInfo::from(&SamplingError::incomplete_turn("pause_turn"));
        assert_eq!(failures[0].kind, expected.kind);
        assert_eq!(failures[0].message, expected.message);
        assert!(!failures[0].is_retryable);
        assert!(
            native_attempts(&events).is_empty(),
            "R10 F4: the exact ordinary pause fixture creates no U1 evidence"
        );
        assert!(!events.iter().any(|event| matches!(
            event,
            SamplingEvent::Completed { .. } | SamplingEvent::Retrying { .. }
        )));
        let (result, events, requests) =
            run_native_fixture(vec![native_script(NativeFixtureEnd::Pause)], 2).await;
        assert_eq!(requests, 1);
        assert!(matches!(
            result.result,
            Err(SamplingError::IncompleteTurn { .. })
        ));
        assert!(
            native_attempts(&events).is_empty(),
            "paused capture and usage must not reach persistence"
        );
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, SamplingEvent::Failed { .. }))
                .count(),
            1
        );
        assert!(!events.iter().any(|e| matches!(
            e,
            SamplingEvent::Completed { .. } | SamplingEvent::Retrying { .. }
        )));
        let mut frames = native_fixture_frames(NativeFixtureEnd::Pause);
        frames.splice(6..6, [
            serde_json::json!({"type":"content_block_start","index":2,"content_block":{"type":"text","text":""}}),
            serde_json::json!({"type":"content_block_delta","index":2,"delta":{"type":"text_delta","text":"x".repeat(512 * 1024)}}),
            serde_json::json!({"type":"content_block_stop","index":2}),
        ]);
        let reply = xai_grok_test_support::ScriptedResponse::sse(
            frames
                .into_iter()
                .map(|frame| xai_grok_test_support::SseEvent::data(frame.to_string()))
                .collect(),
        );
        let (result, events, requests) = run_native_fixture(vec![reply], 2).await;
        assert_eq!(requests, 1);
        assert!(matches!(
            result.result,
            Err(SamplingError::IncompleteTurn { .. })
        ));
        assert!(
            native_attempts(&events).is_empty(),
            "exhausted paused capture still produces no persistence record"
        );
    }

    #[tokio::test]
    async fn native_history_cancelled_queued_submit_releases_lease() {
        use std::future::Future;
        use std::task::Poll;
        use xai_grok_sampling_types::conversation::native_search_history::*;
        let (commands, mut received) = mpsc::unbounded_channel();
        let sampler = crate::handle::SamplerHandle::new(commands);
        let id = RequestId::random();
        let lease = NativeCaptureLease::issue(
            "queued-cancel".into(),
            id.as_str().into(),
            1,
            1,
            NATIVE_SOURCE_BYTES,
        );
        let mut submission = Box::pin(sampler.submit_and_collect_with_native_capture(
            id.clone(),
            ConversationRequest::default(),
            SamplerConfig::default(),
            lease.clone(),
        ));
        std::future::poll_fn(|cx| {
            assert!(submission.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        drop(submission);
        let queued = received.recv().await.unwrap();
        assert!(matches!(
            &queued,
            crate::commands::SamplerCommand::SubmitNativeCapture { .. }
        ));
        let cancellation = received.recv().await.unwrap();
        assert!(
            matches!(cancellation, crate::commands::SamplerCommand::Cancel { request_id } if request_id == id)
        );
        drop(queued);
        assert!(
            lease.is_finished(),
            "R10 F2: a cancelled caller cannot strand its queued native lease"
        );
        assert_eq!(lease.reserve(0), Err(NativeUnavailable::StaleHistory));
    }

    #[tokio::test]
    async fn native_history_unpolled_sampler_task_releases_lease() {
        use std::future::Future;
        use std::task::Poll;
        use xai_grok_sampling_types::conversation::native_search_history::*;
        let (commands, received) = mpsc::unbounded_channel();
        let sampler = crate::handle::SamplerHandle::new(commands);
        let (events, mut event_rx) = mpsc::unbounded_channel();
        let mut actor = crate::actor::SamplerActor {
            cmd_rx: received,
            event_tx: events,
            state: crate::actor::state::ActorState::new(
                SamplerConfig::default(),
                RetryPolicy::default(),
            ),
            tasks: tokio::task::JoinSet::new(),
        };
        let id = RequestId::random();
        let lease = NativeCaptureLease::issue(
            "unpolled".into(),
            id.as_str().into(),
            1,
            1,
            NATIVE_SOURCE_BYTES,
        );
        let mut submission = Box::pin(sampler.submit_and_collect_with_native_capture(
            id,
            ConversationRequest::default(),
            SamplerConfig::default(),
            lease.clone(),
        ));
        std::future::poll_fn(|cx| {
            assert!(submission.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        let queued = actor.cmd_rx.recv().await.unwrap();
        actor.handle_command(queued);
        drop(submission);
        actor.tasks.shutdown().await;
        assert!(
            event_rx.try_recv().is_err(),
            "the task must be aborted before its first poll"
        );
        assert!(
            lease.is_finished(),
            "R10 F2: an unpolled sampler task still owns and releases its native lease"
        );
        assert_eq!(lease.reserve(0), Err(NativeUnavailable::StaleHistory));
    }

    #[tokio::test]
    async fn native_history_rejected_submit_releases_lease() {
        use xai_grok_sampling_types::conversation::native_search_history::*;
        let sampler = crate::handle::SamplerHandle::noop();
        let id = RequestId::random();
        let lease = NativeCaptureLease::issue(
            "rejected".into(),
            id.as_str().into(),
            1,
            1,
            NATIVE_SOURCE_BYTES,
        );
        let result = sampler
            .submit_and_collect_with_native_capture(
                id,
                ConversationRequest::default(),
                SamplerConfig::default(),
                lease.clone(),
            )
            .await;
        assert!(result.result.is_err());
        assert!(
            lease.is_finished(),
            "R10 F2: rejected sampler submission releases its abandoned lease"
        );
        assert_eq!(lease.reserve(0), Err(NativeUnavailable::StaleHistory));
    }

    #[tokio::test]
    async fn native_history_dropped_submit_releases_lease() {
        use std::future::Future;
        use std::task::Poll;
        use xai_grok_sampling_types::conversation::native_search_history::*;
        let (commands, mut received) = mpsc::unbounded_channel();
        let sampler = crate::handle::SamplerHandle::new(commands);
        let id = RequestId::random();
        let lease = NativeCaptureLease::issue(
            "dropped".into(),
            id.as_str().into(),
            1,
            1,
            NATIVE_SOURCE_BYTES,
        );
        let mut submission = Box::pin(sampler.submit_and_collect_with_native_capture(
            id,
            ConversationRequest::default(),
            SamplerConfig::default(),
            lease.clone(),
        ));
        std::future::poll_fn(|cx| {
            assert!(submission.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        let queued = received.recv().await.unwrap();
        assert!(matches!(
            &queued,
            crate::commands::SamplerCommand::SubmitNativeCapture { .. }
        ));
        drop(queued);
        assert!(submission.await.result.is_err());
        assert!(
            lease.is_finished(),
            "R10 F2: a queued submission discarded before task start releases its lease"
        );
        assert_eq!(lease.reserve(0), Err(NativeUnavailable::StaleHistory));
    }

    #[tokio::test]
    async fn native_history_closed_end_receiver_releases_lease() {
        use xai_grok_sampling_types::conversation::native_search_history::*;
        let (events, received) = mpsc::unbounded_channel();
        drop(received);
        let id = RequestId::random();
        let lease = NativeCaptureLease::issue(
            "closed-events".into(),
            id.as_str().into(),
            1,
            1,
            NATIVE_SOURCE_BYTES,
        );
        let cancellation = CancellationToken::new();
        cancellation.cancel();
        run_request_task_with_native_capture(
            id,
            ConversationRequest::default(),
            SamplerConfig {
                base_url: "http://127.0.0.1:1".into(),
                ..Default::default()
            },
            RetryPolicy::default(),
            events,
            cancellation,
            None,
            None,
            Some(lease.clone()),
        )
        .await;
        assert!(
            lease.is_finished(),
            "R10 F2: undeliverable request-end control releases its lease"
        );
        assert_eq!(lease.reserve(0), Err(NativeUnavailable::StaleHistory));
    }

    use futures_util::stream;
    use reqwest::StatusCode;
    use xai_grok_sampling_types::ApiErrorCode;

    #[test]
    fn incomplete_turn_survives_info_synthesis_clone() {
        for cause in [
            "continuation limit reached".to_owned(),
            "Unauthorized (401): maximum context length exceeded".to_owned(),
            "opaque replay refused: 界".repeat(40),
        ] {
            let mut bounded: String = cause
                .chars()
                .take(xai_grok_sampling_types::error::MAX_USER_ERROR_BODY_CHARS)
                .collect();
            if cause.chars().count() > xai_grok_sampling_types::error::MAX_USER_ERROR_BODY_CHARS {
                bounded.push('…');
            }
            let rendered = format!("Server-tool turn is incomplete: {bounded}");
            let expected = serde_json::json!({
                "kind": "IncompleteTurn",
                "status_code": null,
                "message": rendered,
                "is_retryable": false,
                "retry_after_secs": null,
                "model_metadata": null,
            });
            let original = SamplingError::incomplete_turn(&cause);
            let mut info = SamplingErrorInfo::from(&original);
            assert_eq!(
                serde_json::to_value(&info).unwrap(),
                expected,
                "incomplete identity must survive error-to-info classification"
            );
            assert_eq!(info.kind.as_ref(), "incomplete_turn");
            assert_eq!(info.kind.as_ref().parse(), Ok(info.kind));
            for _ in 0..3 {
                info = serde_json::from_value(serde_json::to_value(&info).unwrap()).unwrap();
                let synthesized = synthesize_from_info(&info);
                let cloned = crate::retry::clone_error(&synthesized);
                for error in [&synthesized, &cloned] {
                    assert_eq!(
                        serde_json::to_value(SamplingErrorInfo::from(error)).unwrap(),
                        expected,
                        "incomplete kind and bounded cause must survive synthesis and clone"
                    );
                    assert_eq!(error.to_string(), rendered);
                    for retries in [0, 1, 4] {
                        for limit in [0, 1, 15] {
                            for threshold in [1, 2] {
                                let crate::retry::RetryDecision::Fatal(terminal) =
                                    crate::retry::classify_error(error, retries, limit, threshold)
                                else {
                                    panic!(
                                        "incomplete turns must be fatal under every retry budget"
                                    );
                                };
                                assert_eq!(
                                    serde_json::to_value(SamplingErrorInfo::from(&terminal))
                                        .unwrap(),
                                    expected,
                                    "retry classification must retain incomplete identity"
                                );
                            }
                        }
                    }
                    assert_eq!(
                        crate::retry::format_sampling_error(error, None),
                        rendered,
                        "incomplete formatting must not promise retry or success"
                    );
                }
                info = SamplingErrorInfo::from(&cloned);
            }
        }
    }

    #[test]
    fn strip_reason_invalid_image_is_server_rejected_on_api_and_stream() {
        let api_400 = SamplingError::Api {
            status: StatusCode::BAD_REQUEST,
            message: "Invalid PNG image.".into(),
            model_metadata: None,
            retry_after_secs: None,
            should_retry: None,
            error_code: Some(ApiErrorCode::InvalidImage),
        };
        assert_eq!(
            strip_reason_for_image_error(&api_400),
            StripReason::ServerRejected
        );

        // Responses `response.failed` is synthesized as Api 500 with the wire code.
        let api_500 = SamplingError::Api {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: "invalid_image: Invalid PNG image.".into(),
            model_metadata: None,
            retry_after_secs: None,
            should_retry: None,
            error_code: Some(ApiErrorCode::InvalidImage),
        };
        assert_eq!(
            strip_reason_for_image_error(&api_500),
            StripReason::ServerRejected
        );

        let stream = SamplingError::StreamError {
            error_type: "invalid_request_error".into(),
            message: "Invalid PNG image.".into(),
            code: Some(ApiErrorCode::InvalidImage),
        };
        assert_eq!(
            strip_reason_for_image_error(&stream),
            StripReason::ServerRejected
        );

        let heuristic = SamplingError::StreamError {
            error_type: "overloaded_error".into(),
            message: "The server is overloaded.".into(),
            code: None,
        };
        assert_eq!(
            strip_reason_for_image_error(&heuristic),
            StripReason::PayloadHeuristic
        );
    }

    fn completed_response(
        stop_reason: Option<xai_grok_sampling_types::StopReason>,
        content: &str,
    ) -> ConversationResponse {
        ConversationResponse {
            items: vec![xai_grok_sampling_types::ConversationItem::assistant(
                content,
            )],
            stop_reason,
            usage: None,
            cost_usd_ticks: None,
            message_chunks_emitted: u64::from(!content.is_empty()),
            doom_loop_signals: vec![xai_grok_sampling_types::doom_loop::DoomLoopSignal::parse(
                "exact_repetition:42x3@thinking",
            )],
            stop_message: None,
            message_id: None,
            raw_stop_reason: None,
            stop_sequence: None,
        }
    }

    fn length_completed_event(text: &str) -> SamplingEvent {
        let mut response =
            completed_response(Some(xai_grok_sampling_types::StopReason::Length), text);
        response.doom_loop_signals.clear();
        SamplingEvent::Completed {
            request_id: RequestId::random(),
            response: Box::new(response),
            metrics: Default::default(),
        }
    }

    #[tokio::test]
    async fn messages_display_is_output_and_retag_preserves_request_and_carrier() {
        for raw in [
            serde_json::json!({"type": "server_tool_use", "id": "native-id", "name": "tool_search_tool_bm25", "input": {"query": "shipping"}}),
            serde_json::json!({"type": "tool_search_tool_result", "tool_use_id": "native-id", "content": {"type": "tool_search_tool_search_result", "tool_references": []}}),
        ] {
            let request = RequestId::from("messages-accounting");
            let item = xai_grok_sampling_types::tool_search::ToolSearchItem::from_wire(raw.clone())
                .unwrap();
            let (tx, mut rx) = mpsc::unbounded_channel();
            let output = Arc::new(AtomicBool::new(false));
            let cancel = CancellationToken::new();
            let (gate_tx, gate_rx) = tokio::sync::oneshot::channel::<()>();
            let l2 = async_stream::stream! {
                yield SamplingEvent::MessagesToolSearchDisplay { request_id: request.clone(), item };
                let _ = gate_rx.await;
            };
            let owner = RequestId::from("messages-accounting");
            let task = drive_l2(
                l2,
                owner.clone(),
                &tx,
                &cancel,
                Arc::new(Mutex::new(None)),
                None,
                FailedResponseCapture::default(),
                output.clone(),
                xai_grok_sampling_types::LengthPolicy::Fail,
            );
            tokio::pin!(task);
            tokio::select! {
                biased;
                _ = &mut task => panic!("gated accounting task ended before forwarding"),
                event = rx.recv() => {
                    let event = event.unwrap();
                    assert_eq!(event.request_id(), &owner);
                    let SamplingEvent::MessagesToolSearchDisplay { item, .. } = event else { panic!("display forwarded"); };
                    assert_eq!(item.raw(), &raw);
                    assert!(output.load(Ordering::Relaxed), "display is output before terminal completion");
                }
            }
            drop(gate_tx);
            cancel.cancel();
            let _ = task.await;
        }
    }

    async fn drive_length_event(
        event: SamplingEvent,
        policy: xai_grok_sampling_types::LengthPolicy,
    ) -> AttemptOutcome {
        let (event_tx, _event_rx) = mpsc::unbounded_channel();
        drive_l2(
            stream::iter([event]),
            RequestId::random(),
            &event_tx,
            &CancellationToken::new(),
            Arc::new(Mutex::new(None)),
            None,
            FailedResponseCapture::default(),
            Arc::new(AtomicBool::new(false)),
            policy,
        )
        .await
    }

    async fn terminal_outcome(response: ConversationResponse) -> AttemptOutcome {
        let (event_tx, _event_rx) = mpsc::unbounded_channel();
        drive_l2(
            stream::iter([SamplingEvent::Completed {
                request_id: RequestId::from("terminal-signals"),
                response: Box::new(response),
                metrics: InferenceLatencyStats::default(),
            }]),
            RequestId::from("terminal-signals"),
            &event_tx,
            &CancellationToken::new(),
            Arc::new(Mutex::new(None)),
            None,
            FailedResponseCapture::default(),
            Arc::new(AtomicBool::new(false)),
            xai_grok_sampling_types::LengthPolicy::Fail,
        )
        .await
    }

    #[tokio::test]
    async fn length_and_empty_outcomes_retain_terminal_detector_signals() {
        let length = terminal_outcome(completed_response(
            Some(xai_grok_sampling_types::StopReason::Length),
            "truncated",
        ))
        .await;
        assert!(matches!(
            length,
            AttemptOutcome::Failed {
                doom_loop_signals,
                ..
            } if doom_loop_signals == ["exact_repetition:42x3@thinking".to_string()]
        ));

        let empty = terminal_outcome(completed_response(None, "")).await;
        assert!(matches!(
            empty,
            AttemptOutcome::Empty {
                doom_loop_signals,
                ..
            } if doom_loop_signals == ["exact_repetition:42x3@thinking".to_string()]
        ));
    }

    #[tokio::test]
    async fn terminal_detector_signals_are_bounded_before_forwarding() {
        use crate::doom_loop::{MAX_COLLECTED_DOOM_LOOP_SIGNALS, MAX_DOOM_LOOP_SIGNAL_BYTES};

        let mut response = completed_response(
            Some(xai_grok_sampling_types::StopReason::Length),
            "truncated",
        );
        response.doom_loop_signals =
            std::iter::once(xai_grok_sampling_types::doom_loop::DoomLoopSignal::parse(
                &"x".repeat(MAX_DOOM_LOOP_SIGNAL_BYTES + 1),
            ))
            .chain((0..MAX_COLLECTED_DOOM_LOOP_SIGNALS + 20).map(|index| {
                xai_grok_sampling_types::doom_loop::DoomLoopSignal::parse(&format!(
                    "unknown_{index}@thinking"
                ))
            }))
            .collect();

        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        let outcome = drive_l2(
            stream::iter([SamplingEvent::Completed {
                request_id: RequestId::from("bounded-terminal-signals"),
                response: Box::new(response),
                metrics: InferenceLatencyStats::default(),
            }]),
            RequestId::from("bounded-terminal-signals"),
            &event_tx,
            &CancellationToken::new(),
            Arc::new(Mutex::new(None)),
            None,
            FailedResponseCapture::default(),
            Arc::new(AtomicBool::new(false)),
            xai_grok_sampling_types::LengthPolicy::Fail,
        )
        .await;

        let AttemptOutcome::Failed {
            doom_loop_signals, ..
        } = outcome
        else {
            panic!("length completion must fail");
        };
        assert_eq!(MAX_COLLECTED_DOOM_LOOP_SIGNALS, doom_loop_signals.len());
        assert!(
            doom_loop_signals
                .iter()
                .all(|label| label.len() <= MAX_DOOM_LOOP_SIGNAL_BYTES)
        );
        let SamplingEvent::DoomLoopSignals { triggers, .. } =
            event_rx.try_recv().expect("bounded signal event")
        else {
            panic!("expected detector signal event");
        };
        assert_eq!(doom_loop_signals, triggers);
    }

    #[tokio::test]
    async fn length_policy_fail_converts_completed_to_failed() {
        let outcome = drive_length_event(
            length_completed_event("partial"),
            xai_grok_sampling_types::LengthPolicy::Fail,
        )
        .await;
        assert!(matches!(
            outcome,
            AttemptOutcome::Failed {
                error: SamplingError::MaxTokensTruncation,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn length_policy_salvage_completes_with_partial_content() {
        let outcome = drive_length_event(
            length_completed_event("partial"),
            xai_grok_sampling_types::LengthPolicy::CompletePartial,
        )
        .await;
        let AttemptOutcome::Completed { response, .. } = outcome else {
            panic!("expected completed partial response");
        };
        assert_eq!(response.assistant_text(), "partial");
        assert_eq!(
            response.stop_reason,
            Some(xai_grok_sampling_types::StopReason::Length)
        );
    }

    fn with_tool_call(mut event: SamplingEvent, arguments: &str) -> SamplingEvent {
        let SamplingEvent::Completed { response, .. } = &mut event else {
            unreachable!("helper builds Completed");
        };
        let Some(xai_grok_sampling_types::ConversationItem::Assistant(a)) =
            response.items.last_mut()
        else {
            unreachable!("helper builds a trailing Assistant item");
        };
        a.tool_calls = vec![xai_grok_sampling_types::ToolCall {
            namespace: None,
            id: "call_1".into(),
            name: "do_thing".into(),
            arguments: arguments.into(),
        }];
        event
    }

    /// Argument-truncated tool calls never execute; both salvaging policies still fail them.
    #[tokio::test]
    async fn length_policy_truncated_tool_call_arguments_still_fail() {
        for policy in [
            xai_grok_sampling_types::LengthPolicy::CompleteToolCalls,
            xai_grok_sampling_types::LengthPolicy::CompletePartial,
        ] {
            let event = with_tool_call(length_completed_event("partial"), "{\"x\": \"trunc");
            let outcome = drive_length_event(event, policy).await;
            match outcome {
                AttemptOutcome::Failed { error, .. } => {
                    assert!(matches!(error, SamplingError::MaxTokensTruncation));
                }
                other => panic!("expected Failed(MaxTokensTruncation), got {other:?}"),
            }
        }
    }

    /// Default policy: Length with completed tool calls is delivered for execution, with the Length stop reason kept visible for telemetry.
    #[tokio::test]
    async fn length_policy_default_completes_with_completed_tool_calls() {
        let event = with_tool_call(length_completed_event("partial"), "{\"x\": 1}");
        let outcome =
            drive_length_event(event, xai_grok_sampling_types::LengthPolicy::default()).await;
        match outcome {
            AttemptOutcome::Completed { response, .. } => {
                assert_eq!(response.tool_calls().len(), 1);
                let Some(call) = response.tool_calls().first() else {
                    panic!("expected a tool call");
                };
                assert_eq!(call.arguments.as_ref(), "{\"x\": 1}");
                assert_eq!(
                    response.stop_reason,
                    Some(xai_grok_sampling_types::StopReason::Length)
                );
            }
            other => panic!("expected Completed, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn length_policy_salvage_empty_still_fails() {
        let outcome = drive_length_event(
            length_completed_event(""),
            xai_grok_sampling_types::LengthPolicy::CompletePartial,
        )
        .await;
        assert!(matches!(
            outcome,
            AttemptOutcome::Failed {
                error: SamplingError::MaxTokensTruncation,
                ..
            }
        ));
    }

    #[test]
    fn synthesize_idle_timeout_extracts_elapsed_secs() {
        let info = SamplingErrorInfo {
            kind: SamplingErrorKind::IdleTimeout,
            status_code: None,
            message: "inference idle timeout after 240s with no chunks".to_string(),
            is_retryable: false,
            retry_after_secs: None,
            should_retry: None,
            error_code: None,
            model_metadata: None,
            empty_response_context: None,
            doom_loop_triggers: None,
            doom_loop_aborted_at_chunk: None,
            credential: SentCredential::Unknown,
        };
        let err = synthesize_from_info(&info);
        match err {
            SamplingError::IdleTimeout { elapsed_secs } => assert_eq!(elapsed_secs, 240),
            other => panic!("expected IdleTimeout, got {other:?}"),
        }
    }

    #[test]
    fn synthesize_api_500_round_trips() {
        let info = SamplingErrorInfo {
            kind: SamplingErrorKind::Api,
            status_code: Some(500),
            message: "boom".to_string(),
            is_retryable: true,
            retry_after_secs: None,
            should_retry: Some(false),
            error_code: None,
            model_metadata: None,
            empty_response_context: None,
            doom_loop_triggers: None,
            doom_loop_aborted_at_chunk: None,
            credential: SentCredential::Unknown,
        };
        let err = synthesize_from_info(&info);
        match err {
            SamplingError::Api {
                status,
                message,
                should_retry,
                ..
            } => {
                assert_eq!(status.as_u16(), 500);
                assert_eq!(message, "boom");
                assert_eq!(should_retry, Some(false), "server veto must survive");
            }
            other => panic!("expected Api, got {other:?}"),
        }
    }

    /// A coded invalid-image error must survive the info round trip.
    /// The message alone would not classify, so losing the code would silently disable strip recovery on synthesized failures.
    #[test]
    fn synthesize_preserves_error_code_and_image_classification() {
        let original = SamplingError::Api {
            status: reqwest::StatusCode::BAD_REQUEST,
            message: "some future wording without the legacy phrase".to_string(),
            model_metadata: None,
            retry_after_secs: None,
            should_retry: None,
            error_code: Some(ApiErrorCode::InvalidImage),
        };
        assert!(original.is_image_processing_error());

        let info = SamplingErrorInfo::from(&original);
        assert_eq!(info.error_code, Some(ApiErrorCode::InvalidImage));

        let round_tripped = synthesize_from_info(&info);
        assert!(
            round_tripped.is_image_processing_error(),
            "round-tripped error must still classify: {round_tripped:?}"
        );
    }

    /// A StreamError-sourced info has `status_code: None`; synthesis falls back to a 500 Api error.
    /// That fallback must stay inside the classifier's 400|500 gate.
    /// Otherwise coded mid-stream image rejections silently stop stripping after the round trip.
    #[test]
    fn synthesize_stream_sourced_info_still_classifies_for_strip() {
        let original = SamplingError::StreamError {
            error_type: "invalid_request_error".into(),
            message: "bad image".into(),
            code: Some(ApiErrorCode::InvalidImage),
        };
        assert!(original.is_image_processing_error());

        let info = SamplingErrorInfo::from(&original);
        assert_eq!(info.status_code, None, "stream errors carry no status");

        let round_tripped = synthesize_from_info(&info);
        assert!(
            round_tripped.is_image_processing_error(),
            "stream-sourced round trip must still classify: {round_tripped:?}"
        );
    }

    #[test]
    fn synthesize_rate_limited_preserves_retry_after() {
        let info = SamplingErrorInfo {
            kind: SamplingErrorKind::RateLimited,
            status_code: Some(429),
            message: "slow down".to_string(),
            is_retryable: true,
            retry_after_secs: Some(7),
            should_retry: None,
            error_code: None,
            model_metadata: None,
            empty_response_context: None,
            doom_loop_triggers: None,
            doom_loop_aborted_at_chunk: None,
            credential: SentCredential::Unknown,
        };
        let err = synthesize_from_info(&info);
        match err {
            SamplingError::Api {
                status,
                retry_after_secs,
                ..
            } => {
                assert_eq!(status.as_u16(), 429);
                assert_eq!(retry_after_secs, Some(7));
            }
            other => panic!("expected Api(429), got {other:?}"),
        }
    }

    #[test]
    fn synthesize_serialization_stays_serialization() {
        // Round-trip a REAL error's Display so a Display-template rewording cannot silently reintroduce double-prefixing
        let original = SamplingError::Serialization(
            serde_json::from_str::<i32>("missing field `delta`").unwrap_err(),
        );
        let info = SamplingErrorInfo::from(&original);
        let err = synthesize_from_info(&info);
        assert!(
            matches!(err, SamplingError::Serialization(_)),
            "expected Serialization, got {err:?}"
        );
        assert!(!err.is_retryable());
        assert_eq!(
            err.to_string(),
            info.message,
            "rebuilt Display must round-trip without double-prefixing"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn retry_sleep_returns_immediately_on_cancellation() {
        let cancel_token = CancellationToken::new();
        let parent = tracing::Span::none();
        let sleeper = sleep_or_cancel(Duration::from_secs(120), &cancel_token, 1, &parent);
        tokio::pin!(sleeper);

        cancel_token.cancel();
        assert!(!sleeper.await);
    }

    #[tokio::test(start_paused = true)]
    async fn retry_decision_cancellation_emits_terminal_cancel() {
        let cancel_token = CancellationToken::new();
        cancel_token.cancel();
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        let (completion_tx, completion_rx) = oneshot::channel();
        let mut completion = CompletionState::new(Some(completion_tx));
        let mut retry_count = 0;
        let mut request = ConversationRequest::default();
        let config = SamplerConfig {
            base_url: "http://localhost".into(),
            model: "test-model".into(),
            ..Default::default()
        };
        let mut client = SamplingClient::new(config.clone()).expect("test client");
        let error = SamplingError::EventStreamError("retry me".into());

        let should_continue = apply_retry_decision(
            &error,
            &mut retry_count,
            2,
            &RetryPolicy::default(),
            &event_tx,
            &RequestId::from("cancel-backoff"),
            &mut request,
            &mut client,
            &config,
            &cancel_token,
            &mut completion,
            &tracing::Span::none(),
        )
        .await;

        assert!(!should_continue);
        assert!(matches!(
            event_rx.recv().await,
            Some(SamplingEvent::Retrying { .. })
        ));
        assert!(matches!(
            event_rx.recv().await,
            Some(SamplingEvent::Failed { .. })
        ));
        assert!(
            completion_rx
                .await
                .expect("completion sent")
                .result
                .is_err()
        );
    }

    // CROSSWIRE-1 fixture: a request carrying one of each model-bound item
    // (Reasoning + BackendToolCall) alongside portable user/assistant history.
    fn model_bound_request() -> ConversationRequest {
        use xai_grok_sampling_types as t;
        let web_search: t::rs::WebSearchToolCall = serde_json::from_value(serde_json::json!({
            "action": {"type": "search", "query": "opaque state"},
            "id": "ws_mbs",
            "status": "completed"
        }))
        .expect("valid web search fixture");
        ConversationRequest {
            items: vec![
                t::ConversationItem::user("q1"),
                t::ConversationItem::Reasoning(t::ReasoningItemStore {
                    item: t::rs::ReasoningItem {
                        id: Some("rs_mbs".to_string()),
                        summary: vec![t::rs::SummaryPart::SummaryText(t::rs::SummaryTextContent {
                            text: "private continuation".to_string(),
                        })],
                        content: None,
                        encrypted_content: Some("provider-signature".to_string()),
                        status: None,
                    },
                    mint_tag: None,
                    source_backend: None,
                    redacted_thinking: None,
                }),
                t::ConversationItem::BackendToolCall(t::BackendToolCallItem {
                    kind: t::BackendToolKind::WebSearch(web_search),
                }),
                t::ConversationItem::assistant("a1"),
            ],
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn retry_decision_model_bound_strip_retries_once_then_terminates() {
        // CROSSWIRE-1: the reactive strip is a fail-closed ONE retry.
        // Attempt 1: the classifier matched and the request carries model-bound
        // items -> strip (>0) -> exactly one retry with the portable transcript.
        // Attempt 2: the same rejection on the now-stripped request -> strip == 0
        // -> terminal (no second retry; the loop cannot continue).
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        let (completion_tx, completion_rx) = oneshot::channel();
        let mut completion = CompletionState::new(Some(completion_tx));
        let mut retry_count = 0;
        let mut request = model_bound_request();
        let config = SamplerConfig {
            base_url: "http://localhost".into(),
            model: "test-model".into(),
            ..Default::default()
        };
        let mut client = SamplingClient::new(config.clone()).expect("test client");
        let err = SamplingError::Api {
            status: StatusCode::BAD_REQUEST,
            message: "Invalid 'input[7].content': array too long. Expected an array with maximum length 0. code: array_above_max_length".into(),
            model_metadata: None,
            retry_after_secs: None,
            should_retry: None,
            error_code: None,
        };
        let request_id = RequestId::from("mbs");
        let cancel_token = CancellationToken::new();
        let parent = tracing::Span::none();

        // Attempt 1: strips the model-bound items and retries once.
        let continue1 = apply_retry_decision(
            &err,
            &mut retry_count,
            5,
            &RetryPolicy::default(),
            &event_tx,
            &request_id,
            &mut request,
            &mut client,
            &config,
            &cancel_token,
            &mut completion,
            &parent,
        )
        .await;
        assert!(
            continue1,
            "first model-bound rejection with strippable state retries"
        );
        assert_eq!(retry_count, 1, "exactly one retry is debited");
        assert!(
            request.items.iter().all(|i| {
                !matches!(
                    i,
                    xai_grok_sampling_types::ConversationItem::Reasoning(_)
                        | xai_grok_sampling_types::ConversationItem::BackendToolCall(_)
                )
            }),
            "the retry carries the portable (stripped) transcript"
        );
        assert!(
            matches!(
                event_rx.recv().await,
                Some(SamplingEvent::ModelBoundStateStripped { stripped, .. }) if stripped == 2
            ),
            "XSWITCH-1: the strip event carries both model-bound items and precedes the retry"
        );
        assert!(
            matches!(event_rx.recv().await, Some(SamplingEvent::Retrying { .. })),
            "a retrying event is emitted for the recovery retry"
        );

        // Attempt 2: the same rejection on the stripped request -> terminal.
        let continue2 = apply_retry_decision(
            &err,
            &mut retry_count,
            5,
            &RetryPolicy::default(),
            &event_tx,
            &request_id,
            &mut request,
            &mut client,
            &config,
            &cancel_token,
            &mut completion,
            &parent,
        )
        .await;
        assert!(
            !continue2,
            "a second rejection with nothing left to strip is terminal (cannot loop)"
        );
        assert_eq!(retry_count, 1, "no second retry is debited");
        assert!(
            matches!(event_rx.recv().await, Some(SamplingEvent::Failed { .. })),
            "the terminal rejection emits a failed event"
        );
        let collected = completion_rx.await.expect("terminal completion sent");
        assert!(collected.result.is_err(), "the turn fails with the original error");
    }

    #[tokio::test]
    async fn retry_decision_auth_shaped_401_tags_config_strips_and_retries_once_then_terminates() {
        // AFFINITY-POLICY-1 (apex-ayl.75): the gateway 401 tags-config
        // fail-fast arrives as SamplingError::Auth (the client maps every
        // 401 to Auth). The model-bound check must be consulted BEFORE the
        // auth gate so this one recoverable shape gets the .58 contract:
        // strip + retry-once-then-terminate.
        // Attempt 1: classifier matched (message-keyed needle) + the request
        // carries model-bound items -> strip (>0) -> exactly one retry.
        // Attempt 2: same rejection on the stripped request -> strip == 0
        // -> terminal (fail closed, no loop).
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        let (completion_tx, completion_rx) = oneshot::channel();
        let mut completion = CompletionState::new(Some(completion_tx));
        let mut retry_count = 0;
        let mut request = model_bound_request();
        let config = SamplerConfig {
            base_url: "http://localhost".into(),
            model: "gpt-5.6-sol".into(),
            ..Default::default()
        };
        let mut client = SamplingClient::new(config.clone()).expect("test client");
        // Verbatim probe-D wire shape: the incident body through the client's
        // user-facing message builder, wrapped as the 401 arm emits it.
        let body = r#"{"error":{"message":"Not allowed to access model due to tags configuration. Passed model=gpt-5.6-sol and tags=['East US 2']","type":"internal_server_error","param":null,"code":"401"}}"#;
        let server_message =
            xai_grok_sampling_types::user_facing_api_error_message(
                StatusCode::UNAUTHORIZED,
                body.as_bytes(),
            );
        let err = SamplingError::Auth {
            message: format!(
                "Unauthorized (401) from {}/v1/responses: {server_message}",
                "https://api.example.invalid"
            ),
            credential: xai_grok_sampling_types::SentCredential::Sent,
        };
        let request_id = RequestId::from("aff401");
        let cancel_token = CancellationToken::new();
        let parent = tracing::Span::none();

        // Attempt 1: the auth-SHAPED error must still take the model-bound
        // strip arm (classified before the auth gate), not EmitToSession.
        let continue1 = apply_retry_decision(
            &err,
            &mut retry_count,
            5,
            &RetryPolicy::default(),
            &event_tx,
            &request_id,
            &mut request,
            &mut client,
            &config,
            &cancel_token,
            &mut completion,
            &parent,
        )
        .await;
        assert!(
            continue1,
            "the 401 tags-config rejection with strippable state must retry once \
             (classified model-bound, not a terminal auth error)"
        );
        assert_eq!(retry_count, 1, "exactly one retry is debited");
        assert!(
            request.items.iter().all(|i| {
                !matches!(
                    i,
                    xai_grok_sampling_types::ConversationItem::Reasoning(_)
                        | xai_grok_sampling_types::ConversationItem::BackendToolCall(_)
                )
            }),
            "the retry carries the portable (stripped) transcript"
        );
        assert!(
            matches!(
                event_rx.recv().await,
                Some(SamplingEvent::ModelBoundStateStripped { stripped, .. }) if stripped == 2
            ),
            "the strip event carries both model-bound items and precedes the retry"
        );
        assert!(
            matches!(event_rx.recv().await, Some(SamplingEvent::Retrying { .. })),
            "a retrying event is emitted for the recovery retry"
        );

        // Attempt 2: the same rejection on the stripped request -> terminal.
        let continue2 = apply_retry_decision(
            &err,
            &mut retry_count,
            5,
            &RetryPolicy::default(),
            &event_tx,
            &request_id,
            &mut request,
            &mut client,
            &config,
            &cancel_token,
            &mut completion,
            &parent,
        )
        .await;
        assert!(
            !continue2,
            "a second 401 with nothing left to strip is terminal (fail closed, cannot loop)"
        );
        assert_eq!(retry_count, 1, "no second retry is debited");
        assert!(
            matches!(event_rx.recv().await, Some(SamplingEvent::Failed { .. })),
            "the terminal rejection emits a failed event"
        );
        let collected = completion_rx.await.expect("terminal completion sent");
        assert!(collected.result.is_err(), "the turn fails with the original error");
    }

    #[tokio::test]
    async fn retry_decision_genuine_auth_401_stays_terminal() {
        // Guard (green before AND after the cut): a genuine credential 401
        // (no model-bound needle) keeps the auth-gate terminal path — the
        // pre-auth model-bound precheck must not swallow key-refresh flows.
        let (event_tx, _event_rx) = mpsc::unbounded_channel();
        let (completion_tx, completion_rx) = oneshot::channel();
        let mut completion = CompletionState::new(Some(completion_tx));
        let mut retry_count = 0;
        let mut request = model_bound_request();
        let config = SamplerConfig {
            base_url: "http://localhost".into(),
            model: "test-model".into(),
            ..Default::default()
        };
        let mut client = SamplingClient::new(config.clone()).expect("test client");
        let err = SamplingError::auth_unknown("Invalid or expired credentials");
        let request_id = RequestId::from("auth401");
        let cancel_token = CancellationToken::new();
        let parent = tracing::Span::none();

        let continue1 = apply_retry_decision(
            &err,
            &mut retry_count,
            5,
            &RetryPolicy::default(),
            &event_tx,
            &request_id,
            &mut request,
            &mut client,
            &config,
            &cancel_token,
            &mut completion,
            &parent,
        )
        .await;
        assert!(!continue1, "a genuine credential 401 is terminal (no retry)");
        assert_eq!(retry_count, 0, "no retry is debited");
        assert_eq!(
            request.items.len(),
            4,
            "a genuine credential 401 does NOT strip the request"
        );
        let collected = completion_rx.await.expect("terminal completion sent");
        assert!(collected.result.is_err(), "the turn fails with the original error");
    }

    #[tokio::test]
    async fn tee_captures_first_error_only() {
        let items: Vec<SamplingResult<u32>> = vec![
            Ok(1),
            Err(SamplingError::EventStreamError("first".into())),
            Err(SamplingError::EventStreamError("second".into())),
        ];
        let raw = stream::iter(items).boxed();
        let (mut teed, cell) = tee_errors(raw);
        while teed.next().await.is_some() {}
        let captured = cell.lock().unwrap().take().expect("error captured");
        match captured {
            SamplingError::EventStreamError(msg) => assert_eq!(msg, "first"),
            other => panic!("expected EventStreamError, got {other:?}"),
        }
    }

    // np-fix-order-400-retry (apex ruling 15 addendum 8). Verbatim
    // `response.body` from harness-lab@6eecc97 bk_bucketed_opus55.json.
    const ORDER_400_BODY: &str = include_str!(
        "../../../xai-grok-sampling-types/testdata/order_400/bk_bucketed_opus55_body.json"
    );

    fn order_400_request() -> ConversationRequest {
        use xai_grok_sampling_types as t;
        let mut reasoning = t::synthesized_reasoning_item("OLD_ORDER_THINKING");
        reasoning.encrypted_content = Some("sig-order-400".to_string());
        let mut assistant = t::AssistantItem {
            content: "portable answer".into(),
            tool_calls: Vec::new(),
            // Unowned signed blocks are suppressed before the first send.
            model_id: Some("test".into()),
            model_fingerprint: None,
            reasoning_effort: None,
        };
        assistant.add_tool_call(t::ToolCall {
            namespace: None,
            id: "toolu_order".into(),
            name: "void_invoice".into(),
            arguments: "{}".into(),
        });
        ConversationRequest {
            items: vec![
                t::ConversationItem::user("question for source model"),
                t::ConversationItem::Reasoning(reasoning.into()),
                t::ConversationItem::Assistant(assistant),
                t::ConversationItem::tool_result("toolu_order", "voided"),
                t::ConversationItem::user("follow up"),
            ],
            ..Default::default()
        }
    }

    fn order_400_refusal() -> xai_grok_test_support::ScriptedResponse {
        xai_grok_test_support::ScriptedResponse::json(
            400,
            serde_json::from_str(ORDER_400_BODY).expect("order 400 capture is json"),
        )
    }

    fn order_400_success() -> xai_grok_test_support::ScriptedResponse {
        use serde_json::json;
        let frames = vec![
            json!({"type":"message_start","message":{"id":"msg_order","type":"message","role":"assistant","model":"test","content":[],"stop_reason":null,
                "usage":{"input_tokens":10,"output_tokens":0,"cache_creation_input_tokens":0,"cache_read_input_tokens":3,"cache_creation":{"ephemeral_5m_input_tokens":0,"ephemeral_1h_input_tokens":0}}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"NEW_TURN_REASONING"}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig-new-turn"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"content_block_start","index":1,"content_block":{"type":"text","text":"recovered"}}),
            json!({"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":""}}),
            json!({"type":"content_block_stop","index":1}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},
                "usage":{"input_tokens":10,"output_tokens":5,"thinking_tokens":4,"cache_read_input_tokens":3}}),
            json!({"type":"message_stop"}),
        ];
        xai_grok_test_support::ScriptedResponse::sse(
            frames
                .into_iter()
                .map(|frame| xai_grok_test_support::SseEvent::data(frame.to_string()))
                .collect(),
        )
    }

    fn content_blocks(body: &serde_json::Value) -> Vec<&serde_json::Value> {
        body.get("messages")
            .and_then(|messages| messages.as_array())
            .into_iter()
            .flatten()
            .filter_map(|message| message.get("content").and_then(|content| content.as_array()))
            .flatten()
            .collect()
    }

    fn block_type(block: &serde_json::Value) -> Option<&str> {
        block.get("type").and_then(|kind| kind.as_str())
    }

    struct Order400Run {
        result: crate::handle::CollectedSamplingResult,
        events: Vec<SamplingEvent>,
        bodies: Vec<serde_json::Value>,
    }

    async fn run_order_400(replies: Vec<xai_grok_test_support::ScriptedResponse>) -> Order400Run {
        let server = xai_grok_test_support::MockInferenceServer::start()
            .await
            .expect("mock inference server");
        for reply in replies {
            server.enqueue_response("/v1/messages", reply);
        }
        let config = SamplerConfig {
            base_url: server.url(),
            model: "test".into(),
            api_key: Some("test-key".into()),
            api_backend: ApiBackend::Messages,
            max_retries: Some(5),
            max_completion_tokens: Some(4096),
            ..Default::default()
        };
        let (events_tx, mut received) = mpsc::unbounded_channel();
        let sampler = crate::actor::SamplerActor::spawn(
            config.clone(),
            RetryPolicy {
                max_retries: 5,
                ..Default::default()
            },
            events_tx,
        );
        let result = tokio::time::timeout(
            Duration::from_secs(30),
            sampler.submit_and_collect_with_config(
                RequestId::from("order-400"),
                order_400_request(),
                config,
            ),
        )
        .await
        .expect("order-400 request finished");
        let mut events = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            while let Ok(event) = received.try_recv() {
                events.push(event);
            }
            let terminal = events.iter().any(|event| {
                matches!(
                    event,
                    SamplingEvent::Completed { .. } | SamplingEvent::Failed { .. }
                )
            });
            if terminal || tokio::time::Instant::now() >= deadline {
                break;
            }
            tokio::task::yield_now().await;
        }
        let bodies = server
            .requests()
            .into_iter()
            .filter(|entry| entry.path == "/v1/messages")
            .filter_map(|entry| entry.body)
            .collect();
        Order400Run {
            result,
            events,
            bodies,
        }
    }

    fn assert_keeps_text_and_tool_use(body: &serde_json::Value) {
        let blocks = content_blocks(body);
        assert!(
            blocks.iter().any(|block| {
                block_type(block) == Some("text")
                    && block.get("text").and_then(|text| text.as_str()) == Some("portable answer")
            }),
            "portable assistant text must survive the strip: {body}"
        );
        assert!(
            blocks
                .iter()
                .any(|block| block_type(block) == Some("tool_use")),
            "tool_use must survive the strip: {body}"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn order_400_strips_and_retries_once() {
        let _retry_env = xai_grok_test_support::EnvGuard::unset("GROK_MAX_RETRIES");
        let run = run_order_400(vec![order_400_refusal(), order_400_success()]).await;
        assert_eq!(
            run.bodies.len(),
            2,
            "400 then 200 is exactly two dispatches, got {}",
            run.bodies.len()
        );
        let first = run.bodies.first().expect("first dispatch");
        let second = run.bodies.get(1).expect("second dispatch");
        assert!(
            content_blocks(first).iter().any(|block| {
                block_type(block) == Some("thinking")
                    && block.get("thinking").and_then(|text| text.as_str())
                        == Some("OLD_ORDER_THINKING")
            }),
            "the first body still carries the stored thinking block: {first}"
        );
        assert_keeps_text_and_tool_use(first);
        assert!(
            content_blocks(second).iter().all(|block| {
                !matches!(block_type(block), Some("thinking" | "redacted_thinking"))
            }),
            "the retry body has no thinking content blocks: {second}"
        );
        assert_keeps_text_and_tool_use(second);
        assert_eq!(
            run.events
                .iter()
                .filter(|event| matches!(event, SamplingEvent::ModelBoundStateStripped { .. }))
                .count(),
            1,
            "exactly one persisted strip event"
        );
        assert!(
            run.result.result.is_ok(),
            "the stripped retry succeeds: {:?}",
            run.result.result.as_ref().err()
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn order_400_second_occurrence_fails_closed() {
        let _retry_env = xai_grok_test_support::EnvGuard::unset("GROK_MAX_RETRIES");
        // A third 200 is enqueued so a missing fail-closed branch (a third
        // dispatch) is observable instead of hanging on an empty script.
        let run = run_order_400(vec![
            order_400_refusal(),
            order_400_refusal(),
            order_400_success(),
        ])
        .await;
        assert_eq!(
            run.bodies.len(),
            2,
            "the second order 400 fails closed; no third dispatch, got {}",
            run.bodies.len()
        );
        let err = run
            .result
            .result
            .as_ref()
            .expect_err("the turn fails with the original order 400");
        let rendered = err.to_string();
        assert!(
            rendered.contains("redacted_thinking"),
            "terminal error keeps the original message: {rendered}"
        );
        assert!(
            rendered.contains("cannot be modified"),
            "terminal error keeps the original message: {rendered}"
        );
        assert!(
            run.events
                .iter()
                .any(|event| matches!(event, SamplingEvent::Failed { .. }))
        );
        assert!(
            !run.events
                .iter()
                .any(|event| matches!(event, SamplingEvent::Completed { .. }))
        );
    }
}

#[cfg(test)]
mod enc_boundary_mf6_tests {
    //! apex-mf6 (XW-ENC-AFFINITY-1) RED U3 — the surgical
    //! `StripEncryptedAndRetry` arm driven through the ACTUAL
    //! `apply_retry_decision` seam. Pre-cut: compile-fails (the arm +
    //! `ReasoningItemStore` wrapper are absent).

    use super::*;
    use reqwest::StatusCode;

    fn sig_enc_request() -> ConversationRequest {
        use xai_grok_sampling_types as t;
        let carrier_raw = serde_json::json!({
            "type": "compaction",
            "encrypted_content": "litellm_enc:ZXlJbGVI;carrier-ciphertext",
        });
        ConversationRequest {
            items: vec![
                t::ConversationItem::user("q1"),
                t::ConversationItem::Reasoning(t::ReasoningItemStore {
                    item: t::rs::ReasoningItem {
                        id: Some("encitem_sig_enc_1".to_string()),
                        summary: vec![t::rs::SummaryPart::SummaryText(t::rs::SummaryTextContent {
                            text: "minted under EU2".to_string(),
                        })],
                        content: None,
                        encrypted_content: Some("litellm_enc:ZXlJbGVI;first".to_string()),
                        status: None,
                    },
                    mint_tag: Some("East US 2".to_string()),
                    source_backend: None,
                    redacted_thinking: None,
                }),
                t::ConversationItem::assistant("a1"),
                t::ConversationItem::Reasoning(t::ReasoningItemStore {
                    item: t::rs::ReasoningItem {
                        id: Some("encitem_sig_enc_2".to_string()),
                        summary: vec![t::rs::SummaryPart::SummaryText(t::rs::SummaryTextContent {
                            text: "untagged mint".to_string(),
                        })],
                        content: None,
                        encrypted_content: Some("litellm_enc:ZXlJbGVI;second".to_string()),
                        status: None,
                    },
                    mint_tag: None,
                    source_backend: None,
                    redacted_thinking: None,
                }),
                t::ConversationItem::BackendToolCall(t::BackendToolCallItem {
                    kind: t::BackendToolKind::CodexRawInput(t::CodexRawInputItem {
                        id: "codex_compaction_0".to_string(),
                        raw: carrier_raw,
                        cross_provider_fallback: None,
                        mint_tag: Some("East US 2".to_string()),
                    }),
                }),
                t::ConversationItem::user("q2"),
            ],
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn retry_decision_sig_enc_boundary_bulk_strips_payload_only_u3() {
        // D3 contract, driven end-to-end through the dispatch seam:
        // Attempt 1: SIG-ENC-BOUNDARY 503 + ciphertext present -> BULK strip
        // of every reasoning item (carriers EXCLUDED) -> exactly one retry
        // with the mutated IN-FLIGHT master. PAYLOAD-ONLY: no store write,
        // NO ModelBoundStateStripped event (the store keeps ciphertext +
        // mint_tag; re-pinning recovers continuity).
        // Attempt 2: the same rejection on the stripped request ->
        // stripped == 0 -> terminal (the no-loop guard; unreachable by
        // construction, the guard makes it safe).
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        let (completion_tx, completion_rx) = oneshot::channel();
        let mut completion = CompletionState::new(Some(completion_tx));
        let mut retry_count = 0;
        let mut request = sig_enc_request();
        let config = SamplerConfig {
            base_url: "http://localhost".into(),
            model: "gpt-5.6-terra".into(),
            ..Default::default()
        };
        let mut client = SamplingClient::new(config.clone()).expect("test client");
        let err = SamplingError::Api {
            status: StatusCode::SERVICE_UNAVAILABLE,
            message: "litellm.ServiceUnavailableError: The deployment that produced this encrypted_content is currently unavailable (likely cooled down), and no deployment on the same encryption boundary is configured. Retry later or configure a deployment with the same (api_base, api_key).".into(),
            model_metadata: None,
            retry_after_secs: None,
            should_retry: None,
            error_code: None,
        };
        let request_id = RequestId::from("sig-enc");
        let cancel_token = CancellationToken::new();
        let parent = tracing::Span::none();

        let continue1 = apply_retry_decision(
            &err,
            &mut retry_count,
            5,
            &RetryPolicy::default(),
            &event_tx,
            &request_id,
            &mut request,
            &mut client,
            &config,
            &cancel_token,
            &mut completion,
            &parent,
        )
        .await;
        assert!(continue1, "SIG-ENC-BOUNDARY with strippable ciphertext retries");
        assert_eq!(retry_count, 1, "exactly one retry is debited (bounded max-1)");

        // bulk: BOTH reasoning ciphertexts gone, field-level (items survive)
        let mut reasoning_seen = 0;
        for item in &request.items {
            if let xai_grok_sampling_types::ConversationItem::Reasoning(r) = item {
                reasoning_seen += 1;
                assert!(r.item.encrypted_content.is_none(), "bulk strip removed every reasoning ciphertext");
                // payload-only: the mint provenance survives the strip
                // (the store keeps ciphertext + mint_tag; re-pin recovers)
                let _ = r.mint_tag;
            }
        }
        assert_eq!(reasoning_seen, 2, "reasoning items survive the FIELD-level bulk strip");
        // carrier EXCLUDED: its ciphertext is intact (retain-only, D2)
        let carrier_idx = request
            .items
            .iter()
            .position(|i| matches!(i, xai_grok_sampling_types::ConversationItem::BackendToolCall(_)))
            .expect("carrier present");
        if let xai_grok_sampling_types::ConversationItem::BackendToolCall(b) = &request.items[carrier_idx] {
            if let xai_grok_sampling_types::BackendToolKind::CodexRawInput(raw) = &b.kind {
                assert!(
                    raw.raw.get("encrypted_content").is_some(),
                    "carriers are EXCLUDED from the bulk strip (retain-only)"
                );
            } else {
                panic!("carrier kind changed");
            }
        } else {
            panic!("carrier missing");
        }

        // PAYLOAD-ONLY: no ModelBoundStateStripped event (that event makes
        // the consumer persist the strip to the STORE — D3 forbids it);
        // the only events are the retry pair.
        let ev1 = event_rx.recv().await.expect("first event");
        assert!(
            !matches!(ev1, SamplingEvent::ModelBoundStateStripped { .. }),
            "D3: the surgical arm must NOT emit ModelBoundStateStripped (no store write)"
        );
        assert!(
            matches!(ev1, SamplingEvent::Retrying { .. }),
            "expected the retrying event first, got: {ev1:?}"
        );
        assert!(event_rx.try_recv().is_err(), "no further events (no strip event)");

        // Attempt 2: nothing left to strip -> terminal, fail closed.
        let continue2 = apply_retry_decision(
            &err,
            &mut retry_count,
            5,
            &RetryPolicy::default(),
            &event_tx,
            &request_id,
            &mut request,
            &mut client,
            &config,
            &cancel_token,
            &mut completion,
            &parent,
        )
        .await;
        assert!(!continue2, "second same-class after bulk-strip is terminal (no-loop guard)");
        assert_eq!(retry_count, 1, "no second retry is debited");
        assert!(
            matches!(event_rx.recv().await, Some(SamplingEvent::Failed { .. })),
            "the terminal rejection emits a failed event"
        );
        let collected = completion_rx.await.expect("terminal completion sent");
        assert!(collected.result.is_err(), "the turn fails with the original error");
    }

    #[tokio::test]
    async fn retry_decision_sig_enc_400_dispatches_same_arm_u3() {
        // the 400 invalid_encrypted_content shape takes the same surgical
        // arm (D3: both verbatim phrasings, one class).
        let (event_tx, _event_rx) = mpsc::unbounded_channel();
        let (completion_tx, _completion_rx) = oneshot::channel();
        let mut completion = CompletionState::new(Some(completion_tx));
        let mut retry_count = 0;
        let mut request = sig_enc_request();
        let config = SamplerConfig {
            base_url: "http://localhost".into(),
            model: "gpt-5.6-terra".into(),
            ..Default::default()
        };
        let mut client = SamplingClient::new(config.clone()).expect("test client");
        let err = SamplingError::Api {
            status: StatusCode::BAD_REQUEST,
            message: "The encrypted content SYNTH could not be verified. Reason: Encrypted content could not be decrypted or parsed.".into(),
            model_metadata: None,
            retry_after_secs: None,
            should_retry: None,
            error_code: Some(ApiErrorCode::Other("invalid_encrypted_content".to_string())),
        };
        let request_id = RequestId::from("sig-enc-400");
        let cancel_token = CancellationToken::new();
        let parent = tracing::Span::none();
        let continued = apply_retry_decision(
            &err,
            &mut retry_count,
            5,
            &RetryPolicy::default(),
            &event_tx,
            &request_id,
            &mut request,
            &mut client,
            &config,
            &cancel_token,
            &mut completion,
            &parent,
        )
        .await;
        assert!(continued, "SIG-ENC 400 bulk-strips and retries once");
        assert_eq!(retry_count, 1);
        assert!(
            request.items.iter().all(|i| {
                !matches!(
                    i,
                    xai_grok_sampling_types::ConversationItem::Reasoning(r)
                        if r.item.encrypted_content.is_some()
                )
            }),
            "all reasoning ciphertext stripped on the 400 arm"
        );
    }
}
