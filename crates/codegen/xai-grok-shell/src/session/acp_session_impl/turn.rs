//! Turn execution for `SessionActor`: `handle_prompt`, the sampling loop, and turn-end handling.
use super::*;
use crate::sampling::ToolExposure;
use crate::session::{InputAuthority, SlashAuthority};
use crate::util::dual_clock::DualClock;
use tracing::Instrument;
use xai_grok_tools::implementations::grok_build::task::types::{
    SubagentEvent, SubagentMarkUsageNotAppliedRequest, SubagentWaitPromptDrainedRequest,
};
use xai_grok_tools::types::tool::ToolKind;
static TURNS_ACTIVE: xai_grok_telemetry::activity::ActivityGauge =
    xai_grok_telemetry::activity::ActivityGauge::work(
        xai_grok_telemetry::activity::TURNS_ACTIVE_KEY,
    );
/// Expensive MCP searches without ordinary tool progress; capped calls still receive outputs.
const MAX_DISCOVERY_SEARCHES_WITHOUT_PROGRESS: u32 = 4;
/// Discovery-only continuations are bounded independently of accepted-call pairing.
const MAX_DISCOVERY_FOLLOWUPS_WITHOUT_PROGRESS: u32 = 4;
/// H2 (apex-waj.57, R4): the hard ceiling on an answer's `tools` array — the search
/// declaration's documented default `limit`. Both the call's own `limit` and this
/// constant cap the number of tool definitions the answer carries.
pub(crate) const DISCOVERY_ANSWER_TOOL_CEILING: u64 = 8;

/// Catalog key executed for a stored call, applied before `execute_tool_calls`.
/// A `mcp__<server>` namespace becomes `<server>__<tool>`; an empty one, or one equal to the name
/// (a flat discovered tool, as in `resolve_function_call`), is none. An unknown namespace or a key
/// that fails admission becomes an error name, not the bare tool or a panic. Stored call unchanged.
pub(super) fn execution_tool_name(namespace: Option<&str>, name: &str) -> String {
    let namespace = namespace.filter(|ns| !ns.is_empty() && *ns != name);
    xai_grok_sampling_types::executed_catalog_key(namespace, name)
        .unwrap_or_else(|| format!("mcp-namespace-unresolved:{name}"))
}
/// Synthetic tool for schema-constrained final answers on backends without native
/// output constraints (Messages API); intercepted in the loop, never really executed.
const STRUCTURED_OUTPUT_TOOL: &str = "StructuredOutput";
/// Max times the model may re-call `StructuredOutput` with non-conforming args before the turn ends with the last validation error.
const STRUCTURED_OUTPUT_MAX_RETRIES: u32 = 3;
/// Turn-freeze usage drain: bounds a wedged foreground child at turn end; folds normally land in one or two polls because they run before worktree dispose.
/// The child completion path's bounded parent awaits are sized to fit inside this (compile-time asserted at `PARENT_ACK_TIMEOUT`).
pub(crate) const SUBAGENT_USAGE_DRAIN: std::time::Duration = std::time::Duration::from_secs(120);
/// What a `StructuredOutput` tool call means for the turn (see
/// `handle_structured_output_tool_call`).
enum StructuredOutputStep {
    /// Accepted, or retries exhausted: the carried result is the final output.
    Complete(Result<serde_json::Value, String>),
    /// Non-conforming args; a corrective tool_result was pushed, so re-sample.
    Retry,
    /// No sole StructuredOutput call (absent, or co-emitted with real tools that should run this round).
    Proceed,
}
const TASK_ABORTED_CANCELLATION_CATEGORY: &str = "task_aborted";
/// Outcome-specific fields of a `grok_code.turn_completed` row.
struct TurnTelemetryOutcome {
    outcome: xai_grok_telemetry::events::Outcome,
    cancellation_category: Option<String>,
    error_category: Option<String>,
    error_code: Option<String>,
    error_detail: Option<String>,
}
impl TurnTelemetryOutcome {
    fn from_result(result: &Result<TurnOutcome, acp::Error>) -> Self {
        use xai_grok_telemetry::events::Outcome;
        let (outcome, cancellation_category, error_category, error_code, error_detail) =
            match result {
                Ok(TurnOutcome::Completed { .. }) => (Outcome::Completed, None, None, None, None),
                Ok(TurnOutcome::StationarityEnded) => (
                    Outcome::Completed,
                    Some(crate::session::commands::ACTION_STATIONARITY_CATEGORY.to_string()),
                    None,
                    None,
                    None,
                ),
                Ok(TurnOutcome::Cancelled { category, .. }) => (
                    Outcome::Cancelled,
                    category.map(|c| crate::session::commands::meta_category_str(c).to_string()),
                    None,
                    None,
                    None,
                ),
                Ok(TurnOutcome::MaxTurnsReached { .. }) => (
                    Outcome::Cancelled,
                    Some(crate::session::commands::MAX_TURNS_REACHED_CATEGORY.to_string()),
                    None,
                    None,
                    None,
                ),
                Err(err) => {
                    let (error_category, error_code, error_detail) =
                        SessionActor::turn_error_fields(err);
                    (
                        Outcome::Error,
                        None,
                        Some(error_category),
                        Some(error_code),
                        error_detail,
                    )
                }
            };
        Self {
            outcome,
            cancellation_category,
            error_category,
            error_code,
            error_detail,
        }
    }
    fn task_aborted() -> Self {
        Self {
            outcome: xai_grok_telemetry::events::Outcome::Cancelled,
            cancellation_category: Some(TASK_ABORTED_CANCELLATION_CATEGORY.to_string()),
            error_category: None,
            error_code: None,
            error_detail: None,
        }
    }
    fn error(err: &acp::Error) -> Self {
        let (error_category, error_code, error_detail) = SessionActor::turn_error_fields(err);
        Self {
            outcome: xai_grok_telemetry::events::Outcome::Error,
            cancellation_category: None,
            error_category: Some(error_category),
            error_code: Some(error_code),
            error_detail,
        }
    }
}
/// Emits exactly one `grok_code.turn_completed` per turn task: [`emit`](Self::emit) once the outcome
/// is known, else a `task_aborted` fallback on [`Drop`] when the turn future is aborted first.
struct TurnCompletionEmitter {
    session: Arc<SessionActor>,
    model_id: String,
    started: std::time::Instant,
    emitted: bool,
    context_tokens: Option<u64>,
    turn_tokens: Option<u64>,
}
impl TurnCompletionEmitter {
    fn new(session: Arc<SessionActor>, model_id: String, started: std::time::Instant) -> Self {
        Self {
            session,
            model_id,
            started,
            emitted: false,
            context_tokens: None,
            turn_tokens: None,
        }
    }
    fn record_turn_usage(&mut self, turn_tokens: u64, context_tokens: Option<u64>) {
        self.turn_tokens = Some(turn_tokens);
        self.context_tokens = context_tokens;
    }
    /// Re-anchor the model and duration clock when the turn's work starts (post-setup), so an abort
    /// during the turn measures like a completed turn instead of counting setup time.
    fn begin_turn_work(&mut self, model_id: String, started: std::time::Instant) {
        self.model_id = model_id;
        self.started = started;
    }
    /// Emit an `error` outcome for a setup failure that returns before the turn loop.
    fn emit_error(&mut self, err: &acp::Error) {
        let duration_ms =
            super::turn_task::elapsed_ms_saturating(self.started, std::time::Instant::now());
        let tool_call_count = self.session.events.tool_count_this_turn();
        self.emit(
            TurnTelemetryOutcome::error(err),
            duration_ms,
            tool_call_count,
        );
    }
    fn emit(&mut self, outcome: TurnTelemetryOutcome, duration_ms: u64, tool_call_count: u32) {
        self.emitted = true;
        xai_grok_telemetry::session_ctx::log_event(xai_grok_telemetry::events::TurnCompleted {
            outcome: outcome.outcome,
            duration_ms,
            tool_call_count,
            model_id: self.model_id.clone(),
            session_id: Some(self.session.session_info.id.0.to_string()),
            cancellation_category: outcome.cancellation_category,
            error_category: outcome.error_category,
            error_code: outcome.error_code,
            error_detail: outcome.error_detail,
            context_tokens: self.context_tokens,
            turn_tokens: self.turn_tokens,
        });
    }
}
impl Drop for TurnCompletionEmitter {
    fn drop(&mut self) {
        if self.emitted {
            return;
        }
        let duration_ms =
            super::turn_task::elapsed_ms_saturating(self.started, std::time::Instant::now());
        let tool_call_count = self.session.events.tool_count_this_turn();
        self.emit(
            TurnTelemetryOutcome::task_aborted(),
            duration_ms,
            tool_call_count,
        );
    }
}
/// Parse `raw` as JSON and validate it against a `validator` compiled once per turn.
/// Returns the value on success, or a human-readable error (shown to the model on retry and to the client as `structuredOutputError`).
/// A `validator` of `Err` means the user's schema itself was invalid.
fn validate_structured_output(
    validator: &Result<jsonschema::Validator, String>,
    raw: &str,
) -> Result<serde_json::Value, String> {
    let validator = validator.as_ref().map_err(Clone::clone)?;
    let value: serde_json::Value = serde_json::from_str(raw.trim())
        .map_err(|e| format!("model output was not valid JSON: {e}"))?;
    match validator.validate(&value) {
        Ok(()) => Ok(value),
        Err(e) => Err(format!("output does not match the required schema: {e}")),
    }
}
/// Result of the turn-end usage drain (and cancel's no-drain snapshot).
/// Only [`Self::fail_closed`] marks the ledgers.
/// Sticky and background live are report-level only (tokens still land on the session ledger).
pub(super) struct UsageDrainOutcome {
    /// Query failure, or a foreground child still live after timeout/cancel.
    /// Marks both the prompt and session bills incomplete.
    /// (True apply-miss stains ledgers at fold time via `mark_apply_miss_incomplete`, not here.)
    pub(super) fail_closed: bool,
    /// A background child is still running: only this prompt's report is incomplete; its spend reaches the session ledger at completion.
    pub(super) background_live: bool,
    /// Pin-scoped sticky (session-only attribution or apply-miss report).
    /// Marks the report incomplete only; it does not stain ledgers by itself.
    pub(super) sticky_report: bool,
}
impl UsageDrainOutcome {
    /// Wire / attach incomplete: fail-closed, background, or sticky.
    pub(super) fn report_incomplete(&self) -> bool {
        self.fail_closed || self.background_live || self.sticky_report
    }
    /// Map an outstanding reply without a multi-second drain (cancel path).
    /// Same policy as freeze's terminal outcome: a live foreground child is fail-closed; sticky and background are report-only.
    pub(super) fn from_outstanding_reply(
        reply: Option<
            &xai_grok_tools::implementations::grok_build::task::types::SubagentOutstandingReply,
        >,
    ) -> Self {
        match reply {
            None => Self {
                fail_closed: true,
                background_live: false,
                sticky_report: false,
            },
            Some(r) => Self {
                fail_closed: !r.live_ids.is_empty(),
                background_live: r.background_live,
                sticky_report: r.subagent_usage_not_applied,
            },
        }
    }
}
/// Accumulates a round's per-call token usage and tool-call presence across the agentic loop's model calls, recording running totals on the round span.
/// Kept out of the loop body so telemetry bookkeeping doesn't obscure control flow.
#[derive(Default)]
struct TurnSpanTotals {
    input_tokens: i64,
    output_tokens: i64,
    cache_read_tokens: i64,
    has_tool_call: bool,
}
/// Sums of every completed round's [`TurnSpanTotals`], stamped on the turn's one turn-end
/// snapshot (`take_completed_turn_snapshot`).
#[derive(Default)]
pub(super) struct TurnSampling {
    pub(super) input_tokens: u64,
    pub(super) output_tokens: u64,
    pub(super) cache_read_tokens: u64,
    native_mcp_recovery: NativeMcpRecoveryOpportunity,
}

#[derive(Default)]
pub(super) struct NativeMcpRecoveryOpportunity {
    consumed: bool,
}

impl NativeMcpRecoveryOpportunity {
    pub(super) fn consume(&mut self) -> bool {
        !std::mem::replace(&mut self.consumed, true)
    }

    #[cfg(test)]
    pub(super) fn is_consumed(&self) -> bool {
        self.consumed
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NativeMcpRecoveryPolicy {
    Legacy,
    Responses,
}

impl NativeMcpRecoveryPolicy {
    fn for_bound_request(
        backend: &xai_grok_sampling_types::ApiBackend,
        admission: Option<xai_grok_sampling_types::SearchAdmission>,
    ) -> Self {
        if *backend == xai_grok_sampling_types::ApiBackend::Responses
            && admission.is_some_and(|value| value.admitted())
        {
            Self::Responses
        } else {
            Self::Legacy
        }
    }
}

impl TurnSampling {
    /// Takes the round by value: a late interjection continues the loop after bookkeeping, and
    /// the next fold must see only the new samples.
    fn fold(&mut self, round: TurnSpanTotals) {
        self.input_tokens += round.input_tokens.max(0) as u64;
        self.output_tokens += round.output_tokens.max(0) as u64;
        self.cache_read_tokens += round.cache_read_tokens.max(0) as u64;
    }
}
impl TurnSpanTotals {
    /// Fold one model response into the totals and update the span.
    /// Tokens sum (each call is billed its full prompt); has_tool_call ORs (the final call has none).
    /// `stop_reason` is last-wins (the terminal reason), not summed.
    fn record(&mut self, span: &tracing::Span, response: &ConversationResponse) {
        if let Some(u) = response.usage.as_ref() {
            self.input_tokens += i64::from(u.prompt_tokens);
            self.output_tokens += i64::from(u.completion_tokens);
            self.cache_read_tokens += i64::from(u.cached_prompt_tokens);
            span.record("input_tokens", self.input_tokens);
            span.record("output_tokens", self.output_tokens);
            span.record("cache_read_tokens", self.cache_read_tokens);
        }
        if let Some(sr) = response.stop_reason {
            span.record("stop_reason", sr.as_ref());
        }
        self.has_tool_call |= !response.tool_calls().is_empty();
        span.record("response.has_tool_call", self.has_tool_call);
        record_last_sample(
            span,
            response
                .stop_reason
                .map_or(LAST_SAMPLE_STOP_REASON_UNREPORTED, |sr| sr.into()),
            !response.tool_calls().is_empty(),
            response
                .usage
                .as_ref()
                .map_or(0, |u| i64::from(u.completion_tokens)),
        );
    }
}
/// Single writer for the `last_sample.*` fields, shared by the delivered and failed paths so the field set cannot drift between them.
fn record_last_sample(
    span: &tracing::Span,
    stop_reason: &str,
    has_tool_call: bool,
    output_tokens: i64,
) {
    debug_assert!(
        span.is_disabled() || span.has_field("last_sample.stop_reason"),
        "current span does not declare last_sample.* fields"
    );
    span.record("last_sample.stop_reason", stop_reason);
    span.record("last_sample.has_tool_call", has_tool_call);
    span.record("last_sample.output_tokens", output_tokens);
}
/// Recorded when a response reports no stop reason, so no stale previous-sample value survives.
const LAST_SAMPLE_STOP_REASON_UNREPORTED: &str = "unreported";
/// `last_sample.stop_reason` for a failed call with no reported stop reason.
const LAST_SAMPLE_STOP_REASON_ERROR: &str = "error";
/// Record `last_sample.*` for a failed call `TurnSpanTotals::record` never sees; otherwise the span keeps describing the previous sample.
/// A resubmit's next response overwrites these fields.
pub(super) fn record_failed_sample_on_turn_span(
    span: &tracing::Span,
    kind: xai_grok_sampler::SamplingErrorKind,
) {
    let stop_reason = match kind {
        xai_grok_sampler::SamplingErrorKind::MaxTokensTruncation => {
            xai_grok_sampling_types::StopReason::Length.as_ref()
        }
        _ => LAST_SAMPLE_STOP_REASON_ERROR,
    };
    record_last_sample(span, stop_reason, false, 0);
}
/// How the turn's per-block user-message echo is published to clients / `updates.jsonl`.
/// Turns whose content must not render as a user prompt (notification drain) are hidden by the *pager* via the `hideFromScrollback` chunk meta.
/// The persisted line is never omitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UserEchoMode {
    /// Broadcast live and persist (real user / cron / skill turns).
    Broadcast,
    /// Persist without live broadcast.
    /// Interject-fallback: panes already rendered the text, so a live echo would duplicate it.
    /// Notification drain: model-only content (the UI shows it via side channels: monitor gutter, task pane) that no pane should render live.
    PersistOnly,
}
fn user_echo_mode(prompt_id: &str, input_origin: &InputOrigin) -> UserEchoMode {
    if super::interjection::is_interject_fallback(prompt_id)
        || matches!(
            input_origin.as_prompt_origin(),
            PromptOrigin::NotificationDrain
        )
    {
        UserEchoMode::PersistOnly
    } else {
        UserEchoMode::Broadcast
    }
}
type NativeRequestPreparer<'a> = &'a mut dyn FnMut(
    &mut ConversationRequest,
    &xai_chat_state::RequestTransportBinding,
) -> Result<(), acp::Error>;

impl SessionActor {
    /// Exactly once per turn: the cancel path and the turn's own post-loop both announce.
    pub(super) async fn notify_turn_abort(
        &self,
        epoch: TurnEpoch,
        reason: xai_agent_lifecycle::TurnAbortReason,
    ) {
        if !self.turn_abort.try_mark_announced(epoch) {
            return;
        }
        let input = xai_agent_lifecycle::TurnAbortInput::new(reason);
        for contributor in self.extension_registry.turn_lifecycle_contributors() {
            contributor.on_turn_abort(&input).await;
        }
    }
    /// Run the image-normalization pipeline (re-encode caps, min-side and integrity checks) and return the surviving images.
    /// Compression, re-encode-fallback, and dropped notices are appended to `text_out` and mirrored as `ImageCompressed`/`ImageDropped`.
    /// Only text is appended; image data never enters a string.
    pub(crate) async fn normalize_images_with_notices(
        &self,
        text_out: &mut String,
        images: Vec<acp::ImageContent>,
        is_cursor: bool,
    ) -> Vec<acp::ImageContent> {
        let mut norm_result =
            crate::session::image_normalize::normalize_images(images, is_cursor).await;
        let user_images = std::mem::take(&mut norm_result.images);
        use crate::extensions::notification::ImageCompressedEntry;
        if !norm_result.compressed.is_empty() {
            text_out.push_str(&crate::session::image_normalize::render_compression_notice(
                &norm_result.compressed,
                is_cursor,
            ));
            let message = norm_result
                .compressed
                .iter()
                .map(|c| c.display())
                .collect::<Vec<_>>()
                .join("; ");
            let images = norm_result
                .compressed
                .iter()
                .map(ImageCompressedEntry::from)
                .collect();
            self.send_xai_notification(XaiSessionUpdate::ImageCompressed { images, message })
                .await;
        }
        if !norm_result.re_encode_fallbacks.is_empty() {
            text_out.push_str(
                &crate::session::image_normalize::render_re_encode_fallback_notice(
                    &norm_result.re_encode_fallbacks,
                    is_cursor,
                ),
            );
            self.send_xai_notification(XaiSessionUpdate::ImageCompressed {
                images: vec![],
                message: norm_result.re_encode_fallbacks.join(" "),
            })
            .await;
        }
        if let Some((notice, notes)) = crate::session::image_normalize::dropped_to_envelope(
            std::mem::take(&mut norm_result.dropped),
            is_cursor,
        ) {
            text_out.push_str(&notice);
            self.send_xai_notification(XaiSessionUpdate::ImageDropped { notes })
                .await;
        }
        user_images
    }
    pub(super) fn persist_host_turn_user_echo(&self, text: &str, prompt_id: &str) {
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        let mut chunk_meta = serde_json::Map::new();
        chunk_meta.insert(
            crate::session::storage::HOST_TURN_META_KEY.into(),
            serde_json::json!(true),
        );
        if super::super::PromptOrigin::from_prompt_id(prompt_id).hide_user_echo_from_scrollback() {
            chunk_meta.insert("hideFromScrollback".into(), serde_json::json!(true));
        }
        let update = acp::SessionUpdate::UserMessageChunk(
            acp::ContentChunk::new(acp::ContentBlock::Text(acp::TextContent::new(
                text.to_string(),
            )))
            .meta(Some(chunk_meta)),
        );
        let notification_meta = self.build_notification_meta();
        let notification = acp::SessionNotification::new(self.session_info.id.clone(), update)
            .meta(notification_meta.as_object().cloned());
        let _ = self
            .notifications
            .persistence_tx
            .send(PersistenceMsg::Update(
                crate::session::storage::SessionUpdate::Acp(Box::new(notification)),
            ));
    }
    #[cfg(test)]
    pub(super) async fn handle_prompt(
        self: &Arc<Self>,
        prompt_id: &str,
        prompt_blocks: Vec<acp::ContentBlock>,
        prompt_mode: PromptMode,
        trace_gcs_config: Option<crate::session::repo_changes::TraceExportConfig>,
        artifact_tracker: Option<crate::upload::manifest::ArtifactTracker>,
        prompt_client_identifier: Option<String>,
        prompt_screen_mode: Option<String>,
        verbatim: bool,
        send_now: bool,
        json_schema: Option<serde_json::Value>,
        persist_ack: Option<oneshot::Sender<()>>,
        parsed_prompt_tx: Option<oneshot::Sender<ParsedPromptInfo>>,
    ) -> PromptTurnResult {
        self.signals_handle().increment_turn();
        self.handle_turn_input(TurnInputRequest {
            prompt_id: prompt_id.to_string(),
            input_origin: InputOrigin::from_prompt_id(prompt_id),
            prompt_blocks,
            prompt_mode,
            trace_gcs_config,
            artifact_tracker,
            client_identifier: prompt_client_identifier,
            screen_mode: prompt_screen_mode,
            verbatim,
            send_now,
            json_schema,
            persist_ack,
            parsed_prompt_tx,
            traceparent: None,
            start_gate: None,
        })
        .await
    }
    pub(super) async fn handle_turn_input(
        self: &Arc<Self>,
        request: TurnInputRequest,
    ) -> PromptTurnResult {
        let span = tracing::info_span!(
            "session.handle_prompt",
            session_id = %self.session_info.id.0,
            prompt_id = %request.prompt_id,
            prompt_length = tracing::field::Empty,
            command_name = tracing::field::Empty,
            command_source = tracing::field::Empty,
        );
        if let Some(ref tp) = request.traceparent {
            xai_grok_otel::link_span_to_meta(&span, &serde_json::json!({ "traceparent": tp }));
        }
        self.handle_turn_input_inner(request).instrument(span).await
    }
    async fn handle_turn_input_inner(
        self: &Arc<Self>,
        request: TurnInputRequest,
    ) -> PromptTurnResult {
        let _active = TURNS_ACTIVE.enter();
        let _work = crate::session::handle::WorkGuard::new(self.active_work.clone());
        let TurnInputRequest {
            prompt_id,
            input_origin,
            prompt_blocks,
            prompt_mode,
            trace_gcs_config,
            artifact_tracker,
            client_identifier: prompt_client_identifier,
            screen_mode: prompt_screen_mode,
            verbatim,
            send_now,
            json_schema,
            mut persist_ack,
            parsed_prompt_tx,
            traceparent: _,
            start_gate: _,
        } = request;
        let prompt_id = prompt_id.as_str();
        let handle_prompt_start = std::time::Instant::now();
        self.chat_state_handle
            .record_turn_start(chrono::Utc::now().timestamp_millis());
        self.apply_supported_context_window_selection().await;
        *self.active_skill.lock() = None;
        xai_grok_telemetry::unified_log::info(
            "shell.handle_prompt.start",
            Some(self.session_info.id.0.as_ref()),
            Some(serde_json::json!({
                "prompt_id": prompt_id,
                "block_count": prompt_blocks.len(),
            })),
        );
        let policy = input_origin.policy();
        self.open_subagent_spawn_admission();
        if let Some(reservations) = &self.tool_context.task_completion_reservations
            && let Some(completion_id) = input_origin.completion_id()
        {
            reservations.release(completion_id);
        }
        if policy.authority.is_human_intent() {
            self.invalidate_side_calls_for_new_prompt();
        }
        self.ensure_session_disk_writable().await?;
        let wake_message = match input_origin.as_prompt_origin() {
            super::super::PromptOrigin::SubagentCompleted { subagent_id } => {
                Some(self.build_wake_turn_message(subagent_id).await)
            }
            _ => None,
        };
        let (prompt_blocks, commit_ids) = match wake_message {
            Some(WakeTurnMessage::Digest { text, ids }) => (
                vec![acp::ContentBlock::Text(acp::TextContent::new(text))],
                ids,
            ),
            Some(WakeTurnMessage::Silent) => {
                tracing::info!(prompt_id, "ending wake turn without sampling");
                return ok_end_turn(0, None);
            }
            Some(WakeTurnMessage::KeepBody) | None => (
                prompt_blocks,
                input_origin
                    .completion_id()
                    .map(str::to_owned)
                    .into_iter()
                    .collect(),
            ),
        };
        let prompt_length: usize = prompt_blocks
            .iter()
            .map(|b| match b {
                acp::ContentBlock::Text(t) => t.text.len(),
                _ => 0,
            })
            .sum();
        tracing::Span::current().record("prompt_length", prompt_length as i64);
        let prompt_mode =
            self.resolve_turn_prompt_mode(input_origin.as_prompt_origin(), prompt_mode);
        *self.turn_start_prompt_mode.lock() = prompt_mode;
        *self.turn_prompt_mode.lock() = prompt_mode;
        let _turn_active_guard =
            TurnActiveGuard::activate(self.tool_context.is_turn_active.as_ref());
        let _session_turn_active_guard = TurnActiveGuard::activate(Some(&self.session_turn_active));
        let turn_start_input =
            xai_agent_lifecycle::TurnStartInput::new(input_origin.is_synthetic());
        for contributor in self.extension_registry.turn_lifecycle_contributors() {
            contributor
                .on_turn_start_with_policy(&turn_start_input, policy)
                .await;
        }
        if let Ok(mut pending) = self.rewind_pending_prompt.lock()
            && let Some(prev_text) = pending.take()
        {
            let new_text = prompt_blocks.iter().fold(String::new(), |mut acc, b| {
                if let acp::ContentBlock::Text(t) = b {
                    acc.push_str(&t.text);
                }
                acc
            });
            if new_text.trim() == prev_text.trim() {
                self.signals_handle().record_regeneration();
            } else {
                self.signals_handle().record_edit_and_retry();
            }
        }
        if policy.authority != InputAuthority::ModelAuthoredUntrusted
            && let Some(bash_command) = Self::extract_bash_command(&prompt_blocks)
        {
            return self
                .handle_direct_bash_command(prompt_id, bash_command, &prompt_blocks)
                .await;
        }
        let mut pending_skill_information: Option<String> = None;
        let original_prompt_text = prompt_blocks.iter().fold(String::new(), |mut acc, b| {
            if let acp::ContentBlock::Text(t) = b {
                acc.push_str(&t.text);
            }
            acc
        });
        let mut otel_command_name: Option<String> = None;
        let (resolved, slash_skills, workflow_registry) = match policy.slash {
            SlashAuthority::HumanCatalog => {
                let slash_skills = self.slash_skills_for_resolve().await;
                let skill_rewrite = if crate::session::is_cursor_user_template(
                    &self.agent.borrow().definition().user_message_template,
                ) {
                    slash_commands::SkillSlashRewrite::Passthrough
                } else {
                    slash_commands::SkillSlashRewrite::RewriteToRun
                };
                let availability = self.command_availability().await;
                let (workflow_registry, named_workflows) = self.named_workflow_snapshot();
                let resolved = slash_commands::resolve_human_intent(
                    prompt_blocks,
                    &slash_skills,
                    availability,
                    skill_rewrite,
                    &named_workflows,
                );
                (resolved, slash_skills, Some(workflow_registry))
            }
            SlashAuthority::Inert => (Ok(prompt_blocks), Vec::new(), None),
            SlashAuthority::ModelAuthored => {
                match crate::session::slash_authority::resolve(
                    &prompt_blocks,
                    slash_commands::BUILTIN_COMMANDS,
                ) {
                    crate::session::slash_authority::AuthorityResolution::StaticBuiltin(
                        action,
                    ) => (Err(SlashCommandOutcome::Builtin(action)), Vec::new(), None),
                    crate::session::slash_authority::AuthorityResolution::ModelAuthoredSkillCandidate {
                        command_name,
                        args,
                    } => {
                        let command_name = command_name.to_string();
                        let args = args.to_string();
                        let slash_skills = self.slash_skills_for_resolve().await;
                        let availability = self
                            .command_availability_for_skill_projection()
                            .await;
                        let bridge = self.tool_bridge_handle();
                        let has_skill_loader = bridge
                            .tool_for_kind(xai_grok_tools::types::tool::ToolKind::Read)
                            .await
                            .is_some()
                            || bridge
                                .tool_for_kind(xai_grok_tools::types::tool::ToolKind::Skill)
                                .await
                                .is_some();
                        let resolved = slash_commands::resolve_model_authored_skill(
                            prompt_blocks,
                            &command_name,
                            &args,
                            &slash_skills,
                            availability,
                            has_skill_loader,
                        );
                        (resolved, slash_skills, None)
                    }
                    crate::session::slash_authority::AuthorityResolution::NotSlash => {
                        (Ok(prompt_blocks), Vec::new(), None)
                    }
                }
            }
        };
        let prompt_blocks = match resolved {
            Ok(blocks) => blocks,
            Err(SlashCommandOutcome::Builtin(action)) => {
                let text_block =
                    |text: String| acp::ContentBlock::Text(acp::TextContent::new(text));
                let slash_used = xai_grok_telemetry::events::SlashCommandUsed {
                    command: action.command_name().to_string(),
                    args_provided: action.args_provided(),
                };
                {
                    let span = tracing::Span::current();
                    span.record("command_name", action.command_name());
                    span.record("command_source", "builtin");
                }
                otel_command_name = Some(action.command_name().to_string());
                match action {
                    BuiltinAction::GoalSet {
                        objective,
                        token_budget,
                    } => {
                        xai_grok_telemetry::session_ctx::log_event(slash_used);
                        match self.setup_goal(&objective, token_budget).await {
                            GoalSetupOutcome::Inference { reminder } => {
                                vec![text_block(reminder)]
                            }
                            GoalSetupOutcome::Message(msg) => {
                                self.persist_host_turn_user_echo(&original_prompt_text, prompt_id);
                                self.mark_front_message_committed().await;
                                self.send_host_turn_slash_command_output(&msg).await;
                                return ok_end_turn(0, None);
                            }
                        }
                    }
                    BuiltinAction::GoalResume => {
                        xai_grok_telemetry::session_ctx::log_event(slash_used);
                        match self.resume_goal().await {
                            GoalResumeOutcome::Inference { reminder, user_msg } => {
                                self.send_slash_command_output(&user_msg).await;
                                vec![text_block(reminder)]
                            }
                            GoalResumeOutcome::Message(msg) => {
                                self.persist_host_turn_user_echo(&original_prompt_text, prompt_id);
                                self.mark_front_message_committed().await;
                                self.send_host_turn_slash_command_output(&msg).await;
                                return ok_end_turn(0, None);
                            }
                        }
                    }
                    BuiltinAction::WorkflowLaunch { name, input } => {
                        let Some(workflow_registry) = workflow_registry.as_ref() else {
                            unreachable!("workflow slash commands require human authority")
                        };
                        self.persist_host_turn_user_echo(&original_prompt_text, prompt_id);
                        self.mark_front_message_committed().await;
                        let msg = self
                            .launch_named_workflow(workflow_registry, &name, &input)
                            .await;
                        self.send_host_turn_slash_command_output(&msg).await;
                        return ok_end_turn(0, None);
                    }
                    _ => {
                        if policy.authority.is_human_intent() {
                            self.persist_host_turn_user_echo(&original_prompt_text, prompt_id);
                        }
                        return self.execute_builtin_slash_command(action).await;
                    }
                }
            }
            Err(SlashCommandOutcome::InvokeSkill {
                blocks: original_blocks,
                skills: parsed_skills,
            }) => {
                if let Some(first) = parsed_skills.first() {
                    *self.active_skill.lock() = Some(first.name.clone());
                    otel_command_name = Some(first.name.clone());
                    let span = tracing::Span::current();
                    span.record("command_name", first.name.as_str());
                    span.record(
                        "command_source",
                        if first.plugin_name.is_some() {
                            "plugin"
                        } else {
                            "skill"
                        },
                    );
                }
                for sk in &parsed_skills {
                    xai_grok_telemetry::session_ctx::log_event(
                        xai_grok_telemetry::events::SlashCommandUsed {
                            command: sk.name.clone(),
                            args_provided: !sk.args.is_empty(),
                        },
                    );
                    let skill_source = crate::session::telemetry::skill_source(
                        sk.scope,
                        sk.plugin_name.as_deref(),
                    );
                    xai_grok_telemetry::session_ctx::log_event(
                        xai_grok_telemetry::events::SkillDispatched {
                            skill_name: sk.name.clone(),
                            plugin_source: sk.plugin_name.clone(),
                            trigger: xai_grok_telemetry::events::SkillTrigger::SlashCommand,
                            skill_source: Some(skill_source.to_owned()),
                            skill_origin: sk.origin.clone(),
                        },
                    );
                    xai_grok_telemetry::event_span!(
                        "skill.activated",
                        skill_name = %sk.name,
                        invocation_trigger = "slash_command",
                        skill_source = skill_source,
                    );
                    if let Some(ref pname) = sk.plugin_name {
                        xai_grok_telemetry::session_ctx::log_event(
                            xai_grok_telemetry::events::PluginUsed {
                                plugin_id: pname.clone(),
                                plugin_name: pname.clone(),
                                skill_name: Some(sk.name.clone()),
                                hook_event: None,
                                success: true,
                            },
                        );
                        xai_grok_telemetry::event_span!(
                            "plugin.used",
                            plugin_name = %pname,
                            skill_name = %sk.name,
                        );
                    }
                }
                pending_skill_information = slash_commands::build_skill_information_for_refs(
                    &parsed_skills,
                    &slash_skills,
                    &self.session_id_string(),
                )
                .await;
                original_blocks
            }
        };
        *self.doom_loop_turn_tally.lock() = Default::default();
        self.retain_timed_out_image_strips_for_new_turn();
        self.retain_timed_out_model_bound_strips_for_new_turn();
        self.turn_stream_drained.lock().clear();
        self.events.begin_turn();
        let model_id = self.current_model_id().await;
        let turn_number = self.chat_state_handle.get_prompt_index().await as u64;
        self.current_turn_number.set(turn_number);
        self.long_reasoning_turn_state
            .lock()
            .begin_turn(turn_number, model_id.clone());
        self.transient_retries_prompt_total.set(0);
        self.transient_episode_start.set(None);
        let yolo_mode = self.permissions.is_yolo_mode();
        let msg_count = self.chat_state_handle.get_conversation_len().await;
        let redirect_kind = if policy.authority.is_human_intent() {
            self.events.take_prior_redirect_kind()
        } else {
            None
        };
        self.emit_event(crate::session::events::Event::TurnStarted {
            session_id: self.session_id_string(),
            turn_number,
            model_id: model_id.clone(),
            yolo_mode,
            conversation_message_count: msg_count,
            session_relationship: crate::session::events::SessionRelationship::Primary,
            schema_version: crate::session::events::EVENT_SCHEMA_VERSION.into(),
            redirect_kind,
        });
        self.observability_bridge
            .emit(
                xai_tool_protocol::session_event::SessionEvent::TurnStarted {
                    turn_number,
                    model_id: model_id.clone(),
                    yolo_mode,
                },
            )
            .await;
        let mut turn_completion_emitter = TurnCompletionEmitter::new(
            Arc::clone(self),
            model_id.clone(),
            std::time::Instant::now(),
        );
        self.send_before_turn_event(xai_tool_protocol::turn_hook::BeforeTurnPayload {
            turn_number: self.chat_state_handle.get_prompt_index().await as u64,
            model_id: model_id.clone(),
            yolo_mode: self.permissions.is_yolo_mode(),
            conversation_message_count: msg_count,
            session_relationship: xai_tool_protocol::turn_hook::DEFAULT_SESSION_RELATIONSHIP
                .to_string(),
            schema_version: crate::session::events::EVENT_SCHEMA_VERSION.to_string(),
        })
        .await;
        let turn_idx = self.chat_state_handle.get_prompt_index().await as u64;
        xai_grok_telemetry::session_ctx::log_session_event(crate::agent::session_metrics::Turn {
            session_id: self.session_info.id.0.to_string(),
            turn_number: turn_idx,
        });
        let current_prompt_index = self.chat_state_handle.get_prompt_index().await;
        xai_grok_telemetry::session_ctx::begin_prompt_id();
        let mut chunk_meta = serde_json::Map::new();
        chunk_meta.insert("modelId".into(), serde_json::json!(model_id));
        chunk_meta.insert(
            "promptIndex".into(),
            serde_json::json!(current_prompt_index),
        );
        if input_origin
            .as_prompt_origin()
            .hide_user_echo_from_scrollback()
        {
            chunk_meta.insert("hideFromScrollback".into(), serde_json::json!(true));
        }
        let user_chunk_meta = Some(chunk_meta);
        let text = prompt_blocks.iter().fold(String::new(), |mut acc, b| {
            if let acp::ContentBlock::Text(t) = b {
                acc.push_str(&t.text);
            }
            acc
        });
        let (prompt_block, prompt_additional_context) = if policy.authority
            != InputAuthority::ModelAuthoredUntrusted
        {
            let prompt_gate = self
                .dispatch_prompt_submit_hook(
                    xai_grok_hooks::event::HookPayload::UserPromptSubmit {
                        prompt: Some(text.clone()),
                        subagent_type: self.subagent_type_label(),
                    },
                    Some(prompt_id),
                )
                .await;
            let enforce = self.should_enforce_prompt_block(&policy);
            match prompt_gate.decision {
                xai_grok_hooks::result::PromptDecision::Block { reason, hook_name } if enforce => {
                    (Some((hook_name, reason)), Vec::new())
                }
                xai_grok_hooks::result::PromptDecision::Block { reason, hook_name } => {
                    tracing::info!(%hook_name, %reason, "user_prompt_submit block ignored for non-user origin");
                    self.send_hook_annotation(
                            &format!(
                                "\u{26a0} Prompt block requested by {} (not enforced for this origin): {reason}",
                                xai_grok_hooks::config::hook_display_name(&hook_name)
                            ),
                        )
                        .await;
                    (None, Vec::new())
                }
                xai_grok_hooks::result::PromptDecision::Allow if enforce => {
                    (None, prompt_gate.additional_context)
                }
                xai_grok_hooks::result::PromptDecision::Allow => (None, Vec::new()),
            }
        } else {
            (None, Vec::new())
        };
        if prompt_block.is_some() {
            if let Some(ack) = persist_ack.take() {
                let _ = ack.send(());
            }
        } else {
            self.chat_state_handle.increment_prompt_index();
            *self.tool_context.prompt_index.lock().await = current_prompt_index;
            self.tool_context
                .active_message_parent_prompt_index
                .store(current_prompt_index, std::sync::atomic::Ordering::Release);
            self.file_state_tracker
                .begin_prompt(current_prompt_index)
                .await;
            let trimmed = text.trim().to_string();
            if !trimmed.is_empty() {
                self.chat_state_handle.cache_prompt_text(trimmed);
            }
            let echo_mode = user_echo_mode(prompt_id, &input_origin);
            for block in prompt_blocks.iter() {
                let update = acp::SessionUpdate::UserMessageChunk(
                    acp::ContentChunk::new(block.clone()).meta(user_chunk_meta.clone()),
                );
                let notification_meta = self.build_notification_meta();
                let notification =
                    acp::SessionNotification::new(self.session_info.id.clone(), update)
                        .meta(notification_meta.as_object().cloned());
                if echo_mode == UserEchoMode::PersistOnly {
                    let _ = self
                        .notifications
                        .persistence_tx
                        .send(PersistenceMsg::Update(
                            crate::session::storage::SessionUpdate::Acp(Box::new(notification)),
                        ));
                } else {
                    self.emit_notification_direct(notification).await;
                }
            }
            let crate::session::prompt_parser::ParsedPrompt {
                mut context,
                query,
                skill_information: skill_info,
                images: mut raw_images,
                is_cursor,
            } = match parse_prompt_with_skills(
                &prompt_blocks,
                self.tool_context.cwd.to_path_buf(),
                &self.session_info,
                policy.authority,
                verbatim,
                self.is_cursor_harness(),
                pending_skill_information.take().unwrap_or_default(),
            )
            .await
            {
                Ok(v) => v,
                Err(err) => {
                    tracing::warn!("Invalid prompt: {}", err.message);
                    turn_completion_emitter.emit_error(&err);
                    return Err(err);
                }
            };
            let recovered = if policy.authority == InputAuthority::ModelAuthoredUntrusted {
                0
            } else {
                crate::session::placeholder_images::recover_orphan_placeholders(
                    &query,
                    &mut raw_images,
                    std::path::Path::new(&self.session_info.cwd),
                )
            };
            if recovered > 0 {
                tracing::info!(
                    session_id = %self.session_info.id,
                    recovered,
                    "server-side placeholder fallback: loaded orphan image(s) from disk",
                );
            }
            let query =
                crate::session::placeholder_images::strip_paths_from_image_placeholders(query);
            let query = if send_now && !verbatim {
                xai_interjection_core::frame_user_turn(
                    xai_interjection_core::INTERJECTION_NOTE,
                    &query,
                )
            } else {
                query
            };
            let user_images = self
                .normalize_images_with_notices(&mut context, raw_images, is_cursor)
                .await;
            let (query, extra_images) = if !self.is_cursor_harness() {
                let extraction = xai_grok_tools::util::base64_images::extract_base64_images(query);
                if extraction.images.is_empty() {
                    (extraction.text, Vec::new())
                } else {
                    let cleaned_text = extraction.text;
                    let count = extraction.images.len();
                    tracing::info!(
                        session_id = %self.session_info.id,
                        count,
                        "base64 images extracted from user query",
                    );
                    let acp_imgs: Vec<agent_client_protocol::ImageContent> = extraction
                        .images
                        .into_iter()
                        .map(|img| {
                            agent_client_protocol::ImageContent::new(img.data, img.mime_type)
                        })
                        .collect();
                    let nr =
                        crate::session::image_normalize::normalize_images(acp_imgs, false).await;
                    if !nr.re_encode_fallbacks.is_empty() {
                        tracing::warn!(
                            session_id = %self.session_info.id,
                            notes = %nr.re_encode_fallbacks.join(" "),
                            "Extracted user query image kept original after re-encode failure",
                        );
                    }
                    (cleaned_text, nr.images)
                }
            } else {
                (query, Vec::new())
            };
            let assembled = crate::session::prompt_parser::ParsedPrompt::assemble_parts_with_skills(
                &context,
                &query,
                &skill_info,
                is_cursor,
            );
            let pre_truncation_text = assembled.clone();
            let (user_message, truncated_local_path) = if verbatim {
                (assembled, None)
            } else {
                self.maybe_truncate_large_prompt_with_skills(
                    context,
                    query,
                    skill_info,
                    is_cursor,
                    current_prompt_index,
                )
                .await
            };
            let was_truncated = truncated_local_path.is_some();
            if let Some(tx) = parsed_prompt_tx {
                let _ = tx.send(ParsedPromptInfo {
                    text: user_message.clone(),
                    full_text: if was_truncated {
                        Some(pre_truncation_text)
                    } else {
                        None
                    },
                    local_path: truncated_local_path,
                });
            }
            let _ = self
                .notifications
                .persistence_tx
                .send(PersistenceMsg::ContentChunk(PersistenceContentChunk::new(
                    prompt_blocks.to_vec(),
                )));
            let model_id = self
                .chat_state_handle
                .get_sampling_config()
                .await
                .map(|c| c.model)
                .unwrap_or_default();
            if policy.analytics.is_human_prompt()
                && (self.telemetry_enabled || xai_grok_telemetry::external::is_active())
            {
                let effective_client_identifier =
                    prompt_client_identifier.or_else(|| self.client_identifier.clone());
                let ev = xai_grok_telemetry::events::PromptSubmitted {
                    prompt_length: user_message.len(),
                    model_id,
                    client_identifier: effective_client_identifier,
                    screen_mode: prompt_screen_mode,
                    prompt_text: xai_grok_telemetry::external::is_active()
                        .then(|| user_message.to_owned()),
                    command_name: otel_command_name,
                };
                xai_grok_telemetry::session_ctx::log_event_dual(self.telemetry_enabled, ev);
            }
            self.maybe_inject_mcp_reminder().await;
            self.maybe_inject_date_rollover_reminder().await;
            self.inject_plan_mode_reminders().await;
            self.inject_fork_reminder().await;
            self.inject_resumed_tasks_reminder();
            if policy.authority.is_human_intent() {
                if let Some(gate) = &self.tool_context.task_wake_suppressed {
                    gate.set(false);
                }
                xai_grok_telemetry::unified_log::info(
                    "shell.task_wake.gate_cleared",
                    Some(self.session_info.id.0.as_ref()),
                    Some(serde_json::json!({ "reason": "handle_prompt_user_start" })),
                );
                self.consume_deferred_completions_for_user_turn().await;
            }
            self.drain_between_turn_completions(&commit_ids).await;
            self.inject_workflow_status_reminder().await;
            let user_message = if user_images.is_empty() {
                user_message
            } else if self.is_cursor_harness() {
                self.transcribe_user_images(user_message, &user_images)
                    .await
                    .inspect_err(|err| turn_completion_emitter.emit_error(err))?
            } else {
                let session_dir = crate::session::persistence::ensure_owner_only_session_dir(
                    &crate::session::info::Info {
                        id: self.session_info.id.clone(),
                        cwd: self.session_info.cwd.clone(),
                    },
                )
                .map_err(|e| {
                    crate::sampling::error::local_error(
                        "session_dir_create_failed",
                        format!("failed to create session dir: {:?}", e.kind()),
                    )
                })
                .inspect_err(|err| turn_completion_emitter.emit_error(err))?;
                crate::session::image_describe::persist_and_prepend_image_files(
                    &session_dir,
                    &user_images,
                    &user_message,
                )
                .map_err(|e| {
                    crate::sampling::error::local_error(
                        "assets_save_failed",
                        format!("failed to save user images to assets dir: {:?}", e.kind()),
                    )
                })
                .inspect_err(|err| turn_completion_emitter.emit_error(err))?
            };
            let attached_image_refs = if self.is_cursor_harness() {
                Vec::new()
            } else {
                crate::session::placeholder_images::attached_image_references(&user_images)
            };
            self.tool_bridge_handle()
                .update_resource(xai_grok_tools::types::resources::AttachedImages(
                    attached_image_refs,
                ))
                .await;
            if trace_gcs_config.is_some() {
                self.chat_state_handle.begin_turn_capture();
            }
            let mut user_chat = match input_origin.as_prompt_origin() {
                super::super::PromptOrigin::TaskCompleted { .. } => {
                    ConversationItem::task_completed(user_message)
                }
                super::super::PromptOrigin::SubagentCompleted { .. } => {
                    ConversationItem::subagent_completed(user_message)
                }
                super::super::PromptOrigin::ParentAgentMessage { .. }
                | super::super::PromptOrigin::AgentMessage { .. }
                | super::super::PromptOrigin::ParentHumanMessage { .. } => {
                    ConversationItem::agent_message(user_message)
                }
                super::super::PromptOrigin::WorkflowCompleted { .. } => {
                    ConversationItem::notification_drain(user_message)
                }
                super::super::PromptOrigin::NotificationDrain => {
                    ConversationItem::notification_drain(user_message)
                }
                super::super::PromptOrigin::GoalSummary => {
                    ConversationItem::goal_summary(user_message)
                }
                super::super::PromptOrigin::GoalClassifierNudge => {
                    ConversationItem::goal_classifier_nudge(user_message)
                }
                super::super::PromptOrigin::SchedulerFired => {
                    ConversationItem::scheduler_fired(user_message)
                }
                super::super::PromptOrigin::PlanResume => ConversationItem::user(user_message),
                super::super::PromptOrigin::User => {
                    let mut item = ConversationItem::user(
                        self.maybe_apply_interrupt_envelope(user_message, verbatim),
                    );
                    if let Some(interrupt) = self
                        .events
                        .take_prior_interrupt_category()
                        .and_then(crate::session::events::prior_turn_interrupt_from_cancellation)
                    {
                        item.set_prior_turn_interrupt(interrupt);
                    }
                    item
                }
            };
            user_chat.set_prompt_index(current_prompt_index);
            if !self.is_cursor_harness() {
                for image in &user_images {
                    user_chat.add_image(pick_user_image_url(image));
                }
                for image in &extra_images {
                    user_chat.add_image(format!("data:{};base64,{}", image.mime_type, image.data));
                }
            }
            let mut user_messages = prompt_additional_context
                .into_iter()
                .map(|context| {
                    self.wrap_hook_note(
                        xai_grok_hooks::event::HookEventName::UserPromptSubmit,
                        HookNoteKind::Context,
                        &context.hook_name,
                        &context.text,
                    )
                })
                .collect::<Vec<_>>();
            user_messages.push(user_chat);
            if self
                .chat_state_handle
                .push_user_messages_batch_and_ack(user_messages)
                .await
                .is_some()
            {
                self.mark_front_message_committed().await;
                let commit_ids: Vec<&str> = commit_ids.iter().map(String::as_str).collect();
                self.mark_completions_reported(&commit_ids).await;
                let (flush_tx, flush_rx) = oneshot::channel();
                if self
                    .notifications
                    .persistence_tx
                    .send(PersistenceMsg::FlushAndAck {
                        respond_to: flush_tx,
                    })
                    .is_ok()
                    && matches!(flush_rx.await, Ok(Ok(())))
                {
                    let session_dir = crate::session::persistence::session_dir(&self.session_info);
                    crate::session::fork_status::commit_claim(&session_dir);
                    if let Some(ack) = persist_ack {
                        let _ = ack.send(());
                    }
                } else {
                    tracing::error!(
                        session_id = %self.session_info.id.0,
                        prompt_id = %prompt_id,
                        "user prompt flush barrier failed"
                    );
                }
            } else {
                tracing::error!(
                    session_id = %self.session_info.id.0,
                    prompt_id = %prompt_id,
                    "user prompt commit skipped: chat-state actor unavailable"
                );
            }
        }
        let turn_scope_guard =
            TurnSubagentScopeGuard::new(self.current_prompt_id.clone(), prompt_id.to_string());
        let turn_model_id = self.current_model_id().await;
        let doom_event_model = turn_model_id.clone();
        let turn_timer = std::time::Instant::now();
        turn_completion_emitter.begin_turn_work(turn_model_id.clone(), turn_timer);
        let mut turn_sampling = TurnSampling::default();
        let prompt_was_blocked = prompt_block.is_some();
        let mut result = if let Some((hook_name, reason)) = prompt_block {
            self.state.lock().await.arm_hook_block_hold();
            if let Some(kind) = redirect_kind {
                self.events.set_prior_redirect_kind(kind);
            }
            xai_grok_telemetry::session_ctx::log_event(xai_grok_telemetry::events::HookBlocked {
                hook_name: hook_name.clone(),
                cause: xai_grok_telemetry::events::HookBlockCause::PromptBlocked,
            });
            self.send_hook_annotation(&format!(
                "\u{26a0} Prompt blocked by {}: {reason}",
                xai_grok_hooks::config::hook_display_name(&hook_name)
            ))
            .await;
            Ok(TurnOutcome::Cancelled {
                category: Some(crate::session::events::CancellationCategory::HookDenied),
                context: Some(crate::session::commands::CancellationContext {
                    hook_name: Some(hook_name),
                    reason: Some(reason),
                    ..Default::default()
                }),
            })
        } else {
            let mut round_trace = trace_gcs_config;
            let mut round_artifact = artifact_tracker;
            let mut stop_continuations_this_turn: u32 = 0;
            let salvage_budget = self.length_salvage_budget();
            let mut salvage =
                super::length_salvage::LengthSalvage::new(salvage_budget)
                    // ANTHROPIC-WIRE-2 (cut 4): salvage turns escalate the
                    // continuation cap to max(64K, the alias-aware R5 table row)
                    // — the W1 `responses_budget_fallback` — applied outside the
                    // continue budget (one free retry on the first Length stop).
                    .with_escalation_target(salvage_budget.is_some().then(|| {
                        xai_grok_sampling_types::responses_budget_fallback(&turn_model_id)
                    }));
            loop {
                if self.goal_harness_enabled() {
                    let goal_loop_active = self.goal_tracker.lock().status()
                        == Some(crate::session::goal_tracker::GoalStatus::Active);
                    self.set_goal_loop_active_resource(goal_loop_active).await;
                }
                let round = self
                    .process_conversation_turn_with_recovery(
                        prompt_id,
                        round_trace.take(),
                        round_artifact.take(),
                        json_schema.clone(),
                        &mut salvage,
                        &mut turn_sampling,
                    )
                    .await;
                if !matches!(round, Ok(TurnOutcome::Completed { .. })) {
                    break round;
                }
                if matches!(
                    round,
                    Ok(TurnOutcome::Completed {
                        stop: CompletedStop::Refusal(_),
                        ..
                    })
                ) {
                    self.auto_pause_goal_if_active_with_message(
                        crate::session::goal_tracker::GoalPauseReason::Infra,
                        "The model provider refused this goal round. Use /goal resume to retry."
                            .to_string(),
                    )
                    .await;
                    break round;
                }
                let goal_active = laziness_injection_active(
                    self.goal_harness_enabled(),
                    self.goal_tracker.lock().status(),
                );
                if goal_active {
                    if self.has_runnable_queued_user_row().await {
                        xai_grok_telemetry::unified_log::info(
                            "shell.goal.yielded_to_queued_input",
                            Some(self.session_info.id.0.as_ref()),
                            Some(serde_json::json!({ "prompt_id": prompt_id })),
                        );
                        tracing::info!(
                            "goal turn: yielding to queued user prompts; continuation re-arms \
                             at turn end"
                        );
                        break round;
                    }
                    if crate::session::PromptOrigin::from_prompt_id(prompt_id).is_synthetic()
                        || !self.has_pending_goal_continuation().await
                    {
                        let decision = if self.goal_runs_on_workflow_engine() {
                            self.run_goal_round_end().await
                        } else {
                            self.run_goal_round_end_legacy().await
                        };
                        if let GoalRoundDecision::Continue(directive) = decision {
                            salvage.round_boundary();
                            self.inject_goal_continuation_message(directive).await;
                            continue;
                        }
                    } else {
                        tracing::info!(
                            "goal turn: user prompt runs standalone; a queued continuation \
                             resumes the goal"
                        );
                    }
                }
                match self
                    .run_stop_gate(prompt_id, stop_continuations_this_turn)
                    .await
                {
                    StopGateDecision::AllowStop => break round,
                    StopGateDecision::KeepWorking { feedback } => {
                        stop_continuations_this_turn += 1;
                        salvage.round_boundary();
                        self.chat_state_handle
                            .push_user_message(ConversationItem::stop_hook_feedback(feedback));
                    }
                }
            }
        };
        if matches!(
            result,
            Ok(TurnOutcome::Cancelled { .. }) | Ok(TurnOutcome::MaxTurnsReached { .. })
        ) {
            self.cancel_running_turn_subagents(prompt_id);
        }
        let mut flush_error = self.flush_to_disk().await.err();
        self.file_state_tracker
            .end_prompt(&self.tool_context.fs, current_prompt_index)
            .await;
        if let Some(mut rewind_point) = self
            .file_state_tracker
            .get_rewind_point(current_prompt_index)
            .await
        {
            rewind_point.normalize_to_relative(self.tool_context.cwd.as_ref());
            let _ = self
                .notifications
                .persistence_tx
                .send(PersistenceMsg::RewindPoint(rewind_point));
            if flush_error.is_none() {
                flush_error = self.flush_to_disk().await.err();
            }
        }
        if matches!(
            &result,
            Ok(TurnOutcome::Completed { .. }) | Ok(TurnOutcome::StationarityEnded)
        ) && let Err(error) = self.disk_full_acp_error(flush_error.as_ref())
        {
            result = Err(error);
        }
        let turn_duration_ms =
            super::turn_task::elapsed_ms_saturating(turn_timer, std::time::Instant::now());
        let handle_prompt_elapsed_ms = handle_prompt_start.elapsed().as_millis() as u64;
        xai_grok_telemetry::unified_log::info(
            "shell.handle_prompt.done",
            Some(self.session_info.id.0.as_ref()),
            Some(serde_json::json!({
                "prompt_id": prompt_id,
                "total_elapsed_ms": handle_prompt_elapsed_ms,
                "turn_elapsed_ms": turn_duration_ms,
                "pre_turn_ms": handle_prompt_elapsed_ms.saturating_sub(turn_duration_ms),
                "ok": result.is_ok(),
            })),
        );
        let turn_tool_count = self.events.tool_count_this_turn();
        if !prompt_was_blocked
            && let Ok(Some(bill)) = self.chat_state_handle.try_get_prompt_usage().await
        {
            turn_completion_emitter.record_turn_usage(
                bill.totals.total_tokens(),
                self.chat_state_handle
                    .try_get_estimated_total_tokens()
                    .await,
            );
        }
        turn_completion_emitter.emit(
            TurnTelemetryOutcome::from_result(&result),
            turn_duration_ms,
            turn_tool_count,
        );
        let bridge_outcome = turn_result_to_hook_outcome(&result);
        self.observability_bridge
            .emit(xai_tool_protocol::session_event::SessionEvent::TurnEnded {
                turn_number: current_prompt_index as u64,
                outcome: bridge_outcome,
                duration_ms: turn_duration_ms,
                tool_call_count: turn_tool_count,
                model_id: turn_model_id.clone(),
            })
            .await;
        if xai_grok_telemetry::external::is_active() {
            let committed = self
                .chat_state_handle
                .get_assistant_text_in_turn()
                .await
                .unwrap_or_default();
            let captured = self.streaming_turn_capture.lock().assembled_response_text();
            let trust_committed = matches!(
                &result,
                Ok(TurnOutcome::Completed { .. }) | Ok(TurnOutcome::StationarityEnded)
            );
            let response_text = crate::session::streaming_capture::StreamingTurnCapture::merge_assistant_response_for_otel(
                committed,
                &captured,
                trust_committed,
            );
            xai_grok_telemetry::external::emit(&xai_grok_telemetry::events::AssistantResponse {
                response_length: response_text.len(),
                response_text: (!response_text.is_empty()).then_some(response_text),
            });
        }
        match &result {
            Ok(TurnOutcome::Completed { stop, .. }) => {
                self.emit_turn_ended(
                    crate::session::events::TurnOutcomeLabel::Completed,
                    None,
                    None,
                );
                if let CompletedStop::Refusal(explanation) = stop {
                    self.report_turn_end(
                        prompt_id,
                        TurnEnd::Failed {
                            error: xai_grok_hooks::event::StopFailureKind::InvalidRequest,
                            error_details: None,
                            last_assistant_message: (!explanation.is_empty())
                                .then(|| explanation.clone()),
                        },
                    );
                }
                self.send_after_turn_event(xai_tool_protocol::turn_hook::AfterTurnPayload {
                    turn_number: current_prompt_index as u64,
                    outcome: xai_tool_protocol::turn_hook::TurnHookOutcome::Completed,
                    duration_ms: turn_duration_ms,
                    tool_call_count: turn_tool_count,
                    model_id: turn_model_id.clone(),
                    written_repo_paths: Vec::new(),
                    cancellation_category: None,
                    cancellation_context: None,
                })
                .await;
            }
            Ok(TurnOutcome::StationarityEnded) => {
                self.emit_turn_ended(
                    crate::session::events::TurnOutcomeLabel::Completed,
                    None,
                    None,
                );
                self.send_after_turn_event(xai_tool_protocol::turn_hook::AfterTurnPayload {
                    turn_number: current_prompt_index as u64,
                    outcome: xai_tool_protocol::turn_hook::TurnHookOutcome::Completed,
                    duration_ms: turn_duration_ms,
                    tool_call_count: turn_tool_count,
                    model_id: turn_model_id.clone(),
                    written_repo_paths: Vec::new(),
                    cancellation_category: Some(
                        crate::session::commands::ACTION_STATIONARITY_CATEGORY.to_string(),
                    ),
                    cancellation_context: None,
                })
                .await;
            }
            Ok(TurnOutcome::Cancelled { category, context }) => {
                let context_json = context.as_ref().and_then(|c| serde_json::to_value(c).ok());
                self.emit_turn_ended(
                    crate::session::events::TurnOutcomeLabel::Cancelled,
                    *category,
                    context_json.clone(),
                );
                if let Some(cause) = category
                    && crate::session::events::prior_turn_interrupt_from_cancellation(*cause)
                        .is_some()
                {
                    self.events.set_prior_interrupt_category(*cause);
                }
                self.send_after_turn_event(xai_tool_protocol::turn_hook::AfterTurnPayload {
                    turn_number: current_prompt_index as u64,
                    outcome: xai_tool_protocol::turn_hook::TurnHookOutcome::Cancelled,
                    duration_ms: turn_duration_ms,
                    tool_call_count: turn_tool_count,
                    model_id: turn_model_id.clone(),
                    written_repo_paths: Vec::new(),
                    cancellation_category: cancellation_category_to_wire_string(*category),
                    cancellation_context: context_json,
                })
                .await;
            }
            Ok(TurnOutcome::MaxTurnsReached { limit }) => {
                tracing::info!(limit, "turn ended: max_turns reached");
                self.emit_turn_ended(
                    crate::session::events::TurnOutcomeLabel::Cancelled,
                    None,
                    Some(serde_json::json!({
                        "reason": "max_turns_reached",
                        "limit": limit,
                    })),
                );
                self.send_after_turn_event(xai_tool_protocol::turn_hook::AfterTurnPayload {
                    turn_number: current_prompt_index as u64,
                    outcome: xai_tool_protocol::turn_hook::TurnHookOutcome::Cancelled,
                    duration_ms: turn_duration_ms,
                    tool_call_count: turn_tool_count,
                    model_id: turn_model_id.clone(),
                    written_repo_paths: Vec::new(),
                    cancellation_category: None,
                    cancellation_context: Some(serde_json::json!({
                        "reason": "max_turns_reached",
                        "limit": limit,
                    })),
                })
                .await;
            }
            Err(err) => {
                self.emit_turn_ended(crate::session::events::TurnOutcomeLabel::Error, None, None);
                self.send_after_turn_event(xai_tool_protocol::turn_hook::AfterTurnPayload {
                    turn_number: current_prompt_index as u64,
                    outcome: xai_tool_protocol::turn_hook::TurnHookOutcome::Error,
                    duration_ms: turn_duration_ms,
                    tool_call_count: turn_tool_count,
                    model_id: turn_model_id.clone(),
                    written_repo_paths: Vec::new(),
                    cancellation_category: None,
                    cancellation_context: None,
                })
                .await;
                xai_grok_telemetry::session_ctx::log_session_event(
                    xai_grok_telemetry::events::ApiError {
                        error_category: Self::turn_error_fields(err).0,
                        model_id: turn_model_id.clone(),
                        status_code: None,
                        duration_ms: Some(turn_duration_ms),
                    },
                );
                self.report_turn_end(
                    prompt_id,
                    TurnEnd::Failed {
                        error: Self::stop_failure_error_type(err),
                        error_details: Self::turn_error_detail(err),
                        last_assistant_message: Some(Self::format_turn_error_message(err)),
                    },
                );
            }
        }
        xai_grok_telemetry::session_ctx::log_session_event(
            crate::agent::session_metrics::TurnCompletedLifecycle {
                session_id: self.session_info.id.0.to_string(),
                turn_number: current_prompt_index as u64,
            },
        );
        let doom_tally = std::mem::take(&mut *self.doom_loop_turn_tally.lock());
        if doom_tally.detected() {
            let summary = doom_tally.detection_summary();
            xai_grok_telemetry::session_ctx::log_session_event(
                crate::agent::session_metrics::DoomLoopDetected {
                    session_id: self.session_info.id.0.to_string(),
                    turn_number: current_prompt_index as u64,
                    trigger_count: doom_tally.triggers.len() as u32,
                    detector_kinds: summary.detector_kinds,
                    channels: summary.channels,
                    tightest_tail_threshold: summary.tightest_tail_threshold,
                    max_exact_sequence_tokens: summary.max_exact_sequence_tokens,
                    max_exact_repeat_count: summary.max_exact_repeat_count,
                    recovery_attempts: doom_tally.attempts,
                    model: doom_event_model.clone(),
                },
            );
        }
        if doom_tally.fired() {
            xai_grok_telemetry::session_ctx::log_session_event(
                crate::agent::session_metrics::DoomLoopRecovery {
                    session_id: self.session_info.id.0.to_string(),
                    turn_number: current_prompt_index as u64,
                    attempts: doom_tally.attempts,
                    accepted_after_budget: doom_tally.accepted_after_budget,
                    top_trigger: doom_tally.top_trigger,
                    model: doom_event_model.clone(),
                },
            );
        }
        self.emit_long_reasoning_turn_event();
        match &result {
            Ok(TurnOutcome::Completed { .. }) | Ok(TurnOutcome::StationarityEnded) => {
                for contributor in self.extension_registry.turn_lifecycle_contributors() {
                    contributor
                        .on_turn_done(&xai_agent_lifecycle::TurnDoneInput)
                        .await;
                }
            }
            Ok(TurnOutcome::Cancelled { .. }) | Ok(TurnOutcome::MaxTurnsReached { .. }) => {
                self.notify_turn_abort(
                    self.turn_report.epoch(),
                    xai_agent_lifecycle::TurnAbortReason::Interrupted,
                )
                .await;
            }
            Err(err) => {
                let message = err.to_string();
                let input = xai_agent_lifecycle::TurnErrorInput { message: &message };
                for contributor in self.extension_registry.turn_lifecycle_contributors() {
                    contributor.on_turn_error(&input).await;
                }
            }
        }
        let usage = self.freeze_prompt_usage(prompt_id).await;
        self.persist_live_usage().await;
        drop(turn_scope_guard);
        match result {
            Ok(outcome) => {
                self.chat_state_handle.flush();
                let total_tokens = self.chat_state_handle.get_total_tokens().await;
                let (stop_reason, completion_kind, structured_output) = match outcome {
                    TurnOutcome::Completed {
                        structured_output,
                        stop,
                        ..
                    } => (
                        match stop {
                            CompletedStop::Refusal(_) => acp::StopReason::Refusal,
                            CompletedStop::MaxTokens => acp::StopReason::MaxTokens,
                            CompletedStop::EndTurn => acp::StopReason::EndTurn,
                            // The context-full terminal projects lossily to ACP MaxTokens (the
                            // closest existing ACP semantic — the turn was capacity-bounded; the
                            // ACP enum is #[non_exhaustive] external, no variant is added).
                            // Provenance: frozen-spec@2cbc222c §6.3 L4280 (ruling Q3).
                            CompletedStop::ContextWindowExceeded => acp::StopReason::MaxTokens,
                        },
                        PromptCompletionKind::Completed,
                        structured_output,
                    ),
                    TurnOutcome::StationarityEnded => (
                        acp::StopReason::EndTurn,
                        PromptCompletionKind::StationarityEnded,
                        None,
                    ),
                    TurnOutcome::Cancelled { category, context } => (
                        acp::StopReason::Cancelled,
                        PromptCompletionKind::Cancelled { category, context },
                        None,
                    ),
                    TurnOutcome::MaxTurnsReached { limit } => (
                        acp::StopReason::Cancelled,
                        PromptCompletionKind::MaxTurnsReached { limit },
                        None,
                    ),
                };
                let turn_snapshot = match completion_kind {
                    PromptCompletionKind::Completed | PromptCompletionKind::StationarityEnded => {
                        self.take_completed_turn_snapshot(&turn_sampling).await
                    }
                    _ => None,
                };
                Ok(crate::session::commands::PromptTurnOk {
                    stop_reason,
                    total_tokens,
                    turn_snapshot,
                    completion_kind,
                    structured_output,
                    usage,
                    tool_overrides: None,
                })
            }
            Err(e) => Err(crate::sampling::error::attach_prompt_usage(e, usage)),
        }
    }
    /// Wait for turn-blocking subagents (up to [`SUBAGENT_USAGE_DRAIN`] on the turn task), snapshot, clear sticky.
    /// Background children never gate the drain: the prompt report is marked incomplete immediately and their spend reaches the session ledger when they finish.
    /// Cancel intentionally skips this multi-second drain (actor-loop safety).
    #[tracing::instrument(
        name = "session.freeze_prompt_usage",
        skip_all,
        fields(session_id = %self.session_info.id.0, prompt_id = %prompt_id)
    )]
    pub(super) async fn freeze_prompt_usage(
        &self,
        prompt_id: &str,
    ) -> Option<crate::extensions::notification::PromptUsage> {
        self.freeze_prompt_usage_bounded(prompt_id, SUBAGENT_USAGE_DRAIN)
            .await
    }
    /// [`freeze_prompt_usage`] with an explicit drain bound, for tests.
    pub(super) async fn freeze_prompt_usage_bounded(
        &self,
        prompt_id: &str,
        max_wait: std::time::Duration,
    ) -> Option<crate::extensions::notification::PromptUsage> {
        let drain = self
            .drain_subagent_usage_for_prompt_bounded(prompt_id, max_wait)
            .await;
        self.finalize_usage_from_outcome(prompt_id, drain).await
    }
    /// Must run on the turn task, not the session actor loop, so folds can land.
    pub(super) async fn drain_subagent_usage_for_prompt_bounded(
        &self,
        prompt_id: &str,
        max_wait: std::time::Duration,
    ) -> UsageDrainOutcome {
        let Some(tx) = &self.tool_context.subagent_event_tx else {
            return UsageDrainOutcome {
                fail_closed: false,
                background_live: false,
                sticky_report: false,
            };
        };
        let coordinator_gone = || {
            tracing::warn!(
                prompt_id,
                "outstanding subagent query failed; treating usage as incomplete"
            );
            UsageDrainOutcome {
                fail_closed: true,
                background_live: false,
                sticky_report: false,
            }
        };
        let (respond_to, rx) = tokio::sync::oneshot::channel();
        if tx
            .send(SubagentEvent::WaitPromptDrained(
                SubagentWaitPromptDrainedRequest {
                    parent_session_id: self.session_id_string(),
                    prompt_id: prompt_id.to_string(),
                    respond_to,
                },
            ))
            .is_err()
        {
            return coordinator_gone();
        }
        match tokio::time::timeout(max_wait, rx).await {
            Ok(Ok(reply)) => UsageDrainOutcome {
                fail_closed: false,
                background_live: reply.background_live,
                sticky_report: reply.subagent_usage_not_applied,
            },
            Ok(Err(_)) => coordinator_gone(),
            Err(_) => {
                tracing::warn!(
                    prompt_id,
                    max_wait_ms = max_wait.as_millis() as u64,
                    "subagent usage drain timed out; usage may under-count"
                );
                UsageDrainOutcome {
                    fail_closed: true,
                    background_live: false,
                    sticky_report: false,
                }
            }
        }
    }
    pub(super) async fn snapshot_prompt_usage_marked(
        &self,
        incomplete: bool,
    ) -> Option<crate::extensions::notification::PromptUsage> {
        let actor_background_spend = self
            .unattributed_background_usage
            .swap(false, std::sync::atomic::Ordering::Relaxed);
        let shared_background_spend = self
            .tool_context
            .unattributed_background_usage
            .swap(false, std::sync::atomic::Ordering::Relaxed);
        let incomplete = incomplete || actor_background_spend || shared_background_spend;
        match self.chat_state_handle.try_get_prompt_usage().await {
            Ok(ledger) => {
                let incomplete = incomplete || ledger.as_ref().is_some_and(|l| l.incomplete);
                crate::extensions::notification::PromptUsage::project_from_ledger(
                    ledger.as_ref(),
                    incomplete,
                )
            }
            Err(()) => {
                crate::extensions::notification::PromptUsage::project_from_ledger(None, true)
            }
        }
    }
    /// When freeze did not attach: incomplete if billed or may under-count; else omit.
    pub(super) async fn error_path_usage_fallback(
        &self,
        prompt_id: &str,
    ) -> Option<crate::extensions::notification::PromptUsage> {
        let may_undercount = Self::usage_incomplete_from_reply(
            self.outstanding_reply_for_prompt(prompt_id).await.as_ref(),
        );
        match self.chat_state_handle.try_get_prompt_usage().await {
            Ok(ledger) => crate::extensions::notification::PromptUsage::for_error_path(
                ledger.as_ref(),
                may_undercount,
            ),
            Err(()) => crate::extensions::notification::PromptUsage::for_error_path(None, true),
        }
    }
    /// Sticky incomplete for `prompt_id`, or the live pin when `None`.
    /// Returns true only if the coordinator acked the mark.
    pub(super) async fn mark_subagent_usage_not_applied(&self, prompt_id: Option<&str>) -> bool {
        let resolved = prompt_id
            .map(str::to_owned)
            .or_else(|| self.current_prompt_id.lock().ok().and_then(|g| g.clone()));
        let Some(pid) = resolved else {
            self.unattributed_background_usage
                .store(true, std::sync::atomic::Ordering::Relaxed);
            self.tool_context
                .unattributed_background_usage
                .store(true, std::sync::atomic::Ordering::Relaxed);
            return false;
        };
        let Some(tx) = &self.tool_context.subagent_event_tx else {
            return false;
        };
        let (respond_to, ack) = tokio::sync::oneshot::channel();
        if tx
            .send(SubagentEvent::MarkUsageNotApplied(
                SubagentMarkUsageNotAppliedRequest {
                    parent_session_id: self.session_id_string(),
                    prompt_id: pid,
                    respond_to,
                },
            ))
            .is_err()
        {
            return false;
        }
        ack.await.is_ok()
    }
    /// The message is tagged `SyntheticReason::SystemReminder` so compaction/fork/pruning skip it.
    /// The latter persists a `UserMessageChunk` to `updates.jsonl`, which resume replays; the raw XML would render as a user prompt.
    /// Clients see monitor events only via the structured `x.ai/monitor_event` channel.
    pub(crate) async fn inject_pending_monitor_events(&self) {
        if self.hold_inputs_at_native_safe_point().await {
            return;
        }
        let Some(buffer) = &self.tool_context.monitor_event_buffer else {
            return;
        };
        let mine = buffer.drain_unpinned_matching(|event| {
            event
                .owner_session_id
                .as_deref()
                .is_none_or(|id| id == self.session_info.id.0.as_ref())
        });
        if mine.is_empty() {
            return;
        }
        let Some(body) = xai_grok_tools::reminders::task_completion::format_monitor_events(
            &mine,
            Some(&self.tool_context.task_output_tool_name),
        ) else {
            return;
        };
        let wrapped = xai_grok_tools::reminders::wrap_reminder(&body);
        self.chat_state_handle
            .push_user_message(ConversationItem::system_reminder(wrapped));
        tracing::info!(
            session_id = %self.session_info.id.0,
            count = mine.len(),
            "injected mid-turn monitor events as hidden synthetic user message"
        );
    }
    /// Success. Reset `goal_continuation_streak` to 0. Then call `maybe_queue_goal_continuation` unless `suppress_goal_continuation` (stationarity silent EndTurn).
    /// When the goal is not `Active` (`goal_active_now == false`), both branches are skipped.
    /// Neither streak moves and the existing pause cause is preserved.
    pub(crate) async fn handle_turn_end(
        &self,
        turn_succeeded: bool,
        suppress_goal_continuation: bool,
    ) {
        let goal_active_now = laziness_injection_active(
            self.goal_harness_enabled(),
            self.goal_tracker.lock().status(),
        );
        if turn_succeeded && goal_active_now {
            self.goal_continuation_streak
                .store(0, std::sync::atomic::Ordering::Relaxed);
            if !suppress_goal_continuation {
                self.maybe_queue_goal_continuation().await;
            }
            return;
        }
        if !turn_succeeded && goal_active_now {
            let current_tokens = self.chat_state_handle.get_total_tokens().await as i64;
            if self.enforce_goal_token_budget(current_tokens).await {
                return;
            }
            let streak = self
                .goal_continuation_streak
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                + 1;
            if streak >= GOAL_CONTINUATION_BACKOFF_THRESHOLD {
                self.goal_continuation_streak
                    .store(0, std::sync::atomic::Ordering::Relaxed);
                self.auto_pause_goal_if_active(
                    crate::session::goal_tracker::GoalPauseReason::BackOff,
                )
                .await;
                self.send_slash_command_output(&format!(
                    "Goal auto-paused after {GOAL_CONTINUATION_BACKOFF_THRESHOLD} consecutive \
                     non-completing turns. The model is not making progress. \
                     Use /goal resume to retry or /goal clear to abandon."
                ))
                .await;
            }
        }
    }
    /// Agents with a `completion_requirement` in their definition require the model to call a specific tool before finishing.
    /// If a prompt turn ends without that tool called, this method injects the recovery prompt and re-runs the turn with exponential backoff.
    /// Agents without `completion_requirement` bypass this entirely.
    #[tracing::instrument(
        name = "session.process_conversation_turn_with_recovery",
        skip_all,
        err,
        fields(req_id = %req_id, session_id = %self.session_info.id.0)
    )]
    pub(super) async fn process_conversation_turn_with_recovery(
        self: &Arc<Self>,
        req_id: &str,
        trace_gcs_config: Option<crate::session::repo_changes::TraceExportConfig>,
        artifact_tracker: Option<crate::upload::manifest::ArtifactTracker>,
        json_schema: Option<serde_json::Value>,
        salvage: &mut super::length_salvage::LengthSalvage,
        turn_sampling: &mut TurnSampling,
    ) -> Result<TurnOutcome, acp::Error> {
        let _ = self.compaction.auto_compact_suppressed.compare_exchange(
            crate::session::compaction_config::SUPPRESS_TURN,
            crate::session::compaction_config::SUPPRESS_NONE,
            std::sync::atomic::Ordering::Relaxed,
            std::sync::atomic::Ordering::Relaxed,
        );
        let agent_ref = self.agent.borrow();
        let completion_req = match agent_ref.completion_requirement() {
            Some(req) => req,
            None => {
                return self
                    .process_conversation_turn(
                        req_id,
                        trace_gcs_config,
                        artifact_tracker.as_ref(),
                        json_schema,
                        &mut *salvage,
                        &mut *turn_sampling,
                    )
                    .await;
            }
        };
        let recovery = match &completion_req.recovery {
            Some(r) => r.clone(),
            None => {
                return self
                    .process_conversation_turn(
                        req_id,
                        trace_gcs_config,
                        artifact_tracker.as_ref(),
                        json_schema,
                        &mut *salvage,
                        &mut *turn_sampling,
                    )
                    .await;
            }
        };
        let required_tool = completion_req.tool.clone();
        let recovery_prompt = completion_req.reminder.clone();
        let mut result = self
            .process_conversation_turn(
                req_id,
                trace_gcs_config.clone(),
                artifact_tracker.as_ref(),
                json_schema.clone(),
                &mut *salvage,
                &mut *turn_sampling,
            )
            .await;
        if matches!(
            result,
            Ok(TurnOutcome::MaxTurnsReached { .. }) | Ok(TurnOutcome::StationarityEnded)
        ) {
            return result;
        }
        if let Ok(TurnOutcome::Completed {
            ref tools_called, ..
        }) = result
            && tools_called.iter().any(|name| name == &required_tool)
        {
            tracing::info!(
                "Completion requirement satisfied (tool '{}' called) for session {}",
                required_tool,
                self.session_info.id.0,
            );
            return result;
        }
        let mut attempt = 0u32;
        loop {
            attempt += 1;
            let error_desc = match &result {
                Ok(_) => "Agent finished without completing required task".into(),
                Err(e) => format!("{e:?}"),
            };
            if attempt > recovery.max_retries {
                tracing::error!(
                    "Auto-recovery exhausted after {attempt} attempts for session {}: {error_desc}",
                    self.session_info.id.0,
                );
                self.send_xai_notification(XaiSessionUpdate::AutoRecoveryExhausted {
                    attempts: attempt,
                    error: error_desc,
                })
                .await;
                return result;
            }
            let delay_ms = std::cmp::min(
                recovery.base_delay_ms * 2u64.pow(attempt.saturating_sub(1)),
                recovery.max_delay_ms,
            );
            let delay = std::time::Duration::from_millis(delay_ms);
            tracing::warn!(
                "Auto-recovery attempt {}/{} for session {}: {error_desc}. Retrying in {}ms",
                attempt,
                recovery.max_retries,
                self.session_info.id.0,
                delay.as_millis(),
            );
            self.send_xai_notification(XaiSessionUpdate::AutoRecoveryStarted {
                attempt,
                max_retries: recovery.max_retries,
                error: error_desc,
                delay_ms: delay.as_millis() as u64,
            })
            .await;
            sleep(delay).await;
            salvage.round_boundary();
            let recovery_message = ConversationItem::auto_recovery(recovery_prompt.clone());
            self.chat_state_handle.push_user_message(recovery_message);
            result = self
                .process_conversation_turn(
                    req_id,
                    trace_gcs_config.clone(),
                    artifact_tracker.as_ref(),
                    None,
                    &mut *salvage,
                    &mut *turn_sampling,
                )
                .await;
            if matches!(
                result,
                Ok(TurnOutcome::MaxTurnsReached { .. }) | Ok(TurnOutcome::StationarityEnded)
            ) {
                return result;
            }
            if let Ok(TurnOutcome::Completed {
                ref tools_called, ..
            }) = result
                && tools_called.iter().any(|name| name == &required_tool)
            {
                tracing::info!(
                    "Completion requirement satisfied after {} recovery attempt(s) \
                     (tool '{}' called) for session {}",
                    attempt,
                    required_tool,
                    self.session_info.id.0,
                );
                return result;
            }
        }
    }
    pub(super) fn is_first_turn_memory_score_visible(score: f64) -> bool {
        format!("{score:.2}") != "0.00"
    }
    /// Compute the first-turn memory reminder, if one should be injected.
    /// A block persisted by an earlier session segment (a prior `--resume` process, or a turn before a compaction) is reused verbatim.
    /// [`conversation_has_memory_context`]: crate::session::helpers::memory_context::conversation_has_memory_context.
    pub(crate) async fn first_turn_memory_reminder(&self) -> Option<String> {
        if self
            .memory
            .context_injected
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            return None;
        }
        let is_v2_mode =
            self.memory.is_enabled() && self.memory.mode() == Some(crate::config::MemoryMode::V2);
        let is_v2 = self.memory.can_expose_v2();
        self.memory
            .context_injected
            .store(true, std::sync::atomic::Ordering::Relaxed);
        if is_v2_mode && !is_v2 {
            return None;
        }
        if is_v2 {
            let compact_index = self.memory.v2_config.compact_index_enabled;
            let conversation = self.chat_state_handle.get_conversation().await;
            if crate::session::helpers::memory_context::conversation_has_memory_context(
                &conversation,
            ) {
                tracing::info!(
                    target: xai_grok_telemetry::memory_log::TARGET,
                    "MEMORY_INJECT: persisted v2 manifests reused to preserve prompt cache"
                );
                let block = conversation.first().and_then(|item| match item {
                    xai_grok_sampling_types::ConversationItem::System(sys) => sys
                        .content
                        .find(xai_chat_state::MEMORY_CONTEXT_OPEN_TAG)
                        .and_then(|start| sys.content.get(start..)),
                    _ => None,
                });
                let injected_bytes = block.map(|text| text.len() as u64).unwrap_or(0);
                let estimated_tokens = block
                    .map(xai_token_estimation::estimate_tokens)
                    .unwrap_or(0);
                if injected_bytes > 0 {
                    self.memory.record_injected_bytes(injected_bytes);
                }
                crate::session::memory_observation::log_memory_injection(
                    self.session_info.id.to_string(),
                    xai_grok_telemetry::memory_telemetry::MemoryInjectionOutcome::Skipped,
                    crate::session::memory_observation::MemoryInjectionMetrics {
                        injected_bytes,
                        estimated_tokens,
                        was_reused: true,
                        compact_index,
                        ..Default::default()
                    },
                );
                return None;
            }
            let inject_start = std::time::Instant::now();
            let storage = self.memory.storage()?;
            let context = tokio::task::spawn_blocking(move || {
                crate::session::helpers::memory_context::format_v2_memory_context(
                    &storage,
                    compact_index,
                )
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(std::convert::identity);
            return match context {
                Ok(context) => {
                    let injected_bytes = context.content.len() as u64;
                    self.memory.record_injected_bytes(injected_bytes);
                    crate::session::memory_observation::log_memory_injection(
                        self.session_info.id.to_string(),
                        xai_grok_telemetry::memory_telemetry::MemoryInjectionOutcome::Results,
                        crate::session::memory_observation::MemoryInjectionMetrics {
                            result_count: context
                                .global_entry_count
                                .saturating_add(context.workspace_entry_count),
                            injected_bytes,
                            estimated_tokens: xai_token_estimation::estimate_tokens(
                                &context.content,
                            ),
                            global_entry_count: context.global_entry_count,
                            workspace_entry_count: context.workspace_entry_count,
                            compact_index,
                            duration_ms: inject_start.elapsed().as_millis() as u64,
                            ..Default::default()
                        },
                    );
                    self.memory
                        .injection_count
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    Some(context.content)
                }
                Err(error) => {
                    tracing::warn!(
                        target: xai_grok_telemetry::memory_log::TARGET,
                        %error,
                        "MEMORY_INJECT: failed to generate v2 manifest context"
                    );
                    crate::session::memory_observation::log_memory_injection(
                        self.session_info.id.to_string(),
                        xai_grok_telemetry::memory_telemetry::MemoryInjectionOutcome::Error,
                        crate::session::memory_observation::MemoryInjectionMetrics {
                            compact_index,
                            ..Default::default()
                        },
                    );
                    None
                }
            };
        }
        if !self.memory.initial_injection_config.enabled {
            tracing::info!(
                target: xai_grok_telemetry::memory_log::TARGET,
                "MEMORY_INJECT: first-turn injection disabled by config"
            );
            crate::session::memory_observation::log_memory_injection(
                self.session_info.id.to_string(),
                xai_grok_telemetry::memory_telemetry::MemoryInjectionOutcome::Skipped,
                Default::default(),
            );
            return None;
        }
        let (Some(storage), Some(params)) =
            (self.memory.storage(), self.memory.backend_params.as_ref())
        else {
            crate::session::memory_observation::log_memory_injection(
                self.session_info.id.to_string(),
                xai_grok_telemetry::memory_telemetry::MemoryInjectionOutcome::Skipped,
                Default::default(),
            );
            return None;
        };
        let conversation = self.chat_state_handle.get_conversation().await;
        if crate::session::helpers::memory_context::conversation_has_memory_context(&conversation) {
            tracing::info!(
                target: xai_grok_telemetry::memory_log::TARGET,
                "MEMORY_INJECT: existing memory-context block present in system message -- skipping re-injection to preserve prompt cache"
            );
            crate::session::memory_observation::log_memory_injection(
                self.session_info.id.to_string(),
                xai_grok_telemetry::memory_telemetry::MemoryInjectionOutcome::Skipped,
                Default::default(),
            );
            return None;
        }
        use xai_grok_tools::types::memory_backend::MemoryBackend as _;
        let (injection_params, configured_min_score) =
            build_initial_injection_backend_params(params, &self.memory.initial_injection_config);
        let backend = crate::session::memory::MemoryBackendImpl::from_session_params(
            storage,
            &injection_params,
        );
        let raw_query =
            crate::session::helpers::session_compact::extract_last_real_user_query(&conversation)
                .unwrap_or_default();
        let was_greeting = raw_query.is_empty()
            || raw_query.len() < 20
            || crate::session::helpers::memory_context::is_greeting(&raw_query);
        let query = if was_greeting {
            "project conventions preferences architecture".to_string()
        } else {
            raw_query
        };
        let inject_start = std::time::Instant::now();
        let inject_search_span =
            xai_grok_telemetry::region::Region::from_span(tracing::info_span!(
                "memory.inject_search",
                result_count = tracing::field::Empty,
                elapsed_ms = tracing::field::Empty,
            ));
        let search_result = backend.search(&query, 6, configured_min_score).await;
        inject_search_span
            .span()
            .record("elapsed_ms", inject_start.elapsed().as_millis() as i64);
        inject_search_span.span().record(
            "result_count",
            search_result.as_ref().map(|r| r.len()).unwrap_or(0) as i64,
        );
        inject_search_span.close();
        let (outcome, mut inject_results) = match search_result {
            Ok(results) if results.is_empty() => (
                xai_grok_telemetry::memory_telemetry::MemoryInjectionOutcome::Empty,
                results,
            ),
            Ok(results) => (
                xai_grok_telemetry::memory_telemetry::MemoryInjectionOutcome::Results,
                results,
            ),
            Err(error) => {
                tracing::warn!(
                    target: xai_grok_telemetry::memory_log::TARGET,
                    %error,
                    "MEMORY_INJECT_SEARCH: search failed"
                );
                (
                    xai_grok_telemetry::memory_telemetry::MemoryInjectionOutcome::Error,
                    Vec::new(),
                )
            }
        };
        inject_results.retain(|result| Self::is_first_turn_memory_score_visible(result.score));
        let outcome = if outcome
            == xai_grok_telemetry::memory_telemetry::MemoryInjectionOutcome::Results
            && inject_results.is_empty()
        {
            xai_grok_telemetry::memory_telemetry::MemoryInjectionOutcome::Empty
        } else {
            outcome
        };
        let result_count = inject_results.len();
        let top_score = inject_results.first().map_or(0.0, |result| result.score);
        let total_snippet_chars = inject_results
            .iter()
            .map(|result| result.snippet.len())
            .sum();
        tracing::info!(
            target: xai_grok_telemetry::memory_log::TARGET,
            configured_min_score,
            result_count,
            "MEMORY_INJECT_SEARCH: completed"
        );
        crate::session::memory_observation::log_memory_injection(
            self.session_info.id.to_string(),
            outcome,
            crate::session::memory_observation::MemoryInjectionMetrics {
                is_greeting_fallback: was_greeting,
                result_count,
                total_snippet_chars,
                top_score,
                configured_min_score,
                duration_ms: inject_start.elapsed().as_millis() as u64,
                ..Default::default()
            },
        );
        crate::session::helpers::memory_context::format_memory_reminder(&inject_results)
    }

    /// `Some(None)` delivers an appended item; `Some(Some(text))` uses the System head.
    async fn memory_for_build(&self, awaiting_continuation: bool) -> Option<Option<String>> {
        if self
            .memory
            .context_injected
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            return None;
        }
        if !self.memory.is_enabled() {
            return self.first_turn_memory_reminder().await.map(Some);
        }
        let covered = self.native_checkpoint_covers_history().await;
        if covered && awaiting_continuation {
            return None;
        }
        if (covered || self.current_row_native_history().await
            == xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::Selected)
            && crate::session::helpers::memory_context::conversation_has_memory_reminder_item(
                &self.chat_state_handle.get_conversation().await,
                self.reminder_wrapper_tag(),
            )
        {
            self.memory.context_injected.store(true, std::sync::atomic::Ordering::Relaxed);
            return None;
        }
        if !covered {
            return self.first_turn_memory_reminder().await.map(Some);
        }
        let text = self.first_turn_memory_reminder().await?;
        self.push_system_reminder_with_tag(&text, self.reminder_wrapper_tag());
        Some(None)
    }

    pub(super) async fn native_checkpoint_covers_history(&self) -> bool {
        if self.current_row_native_history().await
            != xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::Selected
        {
            return false;
        }
        self.chat_state_handle
            .read_native_history()
            .await
            .as_ref()
            .is_ok_and(|read| {
                read.checkpoint
                    .as_ref()
                    .is_some_and(|checkpoint| checkpoint.record.history_boundary.items > 0)
            })
    }

    /// Inspect `tool_calls` for a `StructuredOutput` call and decide the turn's next step, pushing the call's `tool_result` as a side effect.
    /// The pushed result is a correction, a retry error, or the terminal answer.
    /// Validates the args against `validator` and bumps `retries` on a non-conforming retry.
    async fn handle_structured_output_tool_call(
        &self,
        tool_calls: &mut Vec<xai_grok_sampling_types::conversation::ToolCall>,
        validator: &Result<jsonschema::Validator, String>,
        retries: &mut u32,
    ) -> StructuredOutputStep {
        let Some(pos) = tool_calls
            .iter()
            .position(|tc| tc.name == STRUCTURED_OUTPUT_TOOL)
        else {
            return StructuredOutputStep::Proceed;
        };
        if tool_calls.len() > 1 {
            for tc in tool_calls
                .iter()
                .filter(|tc| tc.name == STRUCTURED_OUTPUT_TOOL)
            {
                self.chat_state_handle
                    .push_tool_result(ConversationItem::tool_result_error(
                        tc.id.as_ref().to_owned(),
                        "Call StructuredOutput alone, exactly once, after all other tools finish.",
                    ));
            }
            tool_calls.retain(|tc| tc.name != STRUCTURED_OUTPUT_TOOL);
            return StructuredOutputStep::Proceed;
        }
        let Some(tc) = tool_calls.get(pos) else {
            return StructuredOutputStep::Proceed;
        };
        let call_id = tc.id.as_ref().to_owned();
        let validated = validate_structured_output(validator, &tc.arguments);
        if let Err(err) = &validated
            && *retries < STRUCTURED_OUTPUT_MAX_RETRIES
        {
            *retries += 1;
            self.chat_state_handle
                .push_tool_result(ConversationItem::tool_result_error(
                    call_id,
                    format!("{err}\nFix the arguments and call StructuredOutput again."),
                ));
            return StructuredOutputStep::Retry;
        }
        self.chat_state_handle.push_tool_result(match &validated {
            Ok(_) => ConversationItem::tool_result(call_id, "Structured output accepted."),
            Err(err) => ConversationItem::tool_result_error(call_id, err.clone()),
        });
        StructuredOutputStep::Complete(validated)
    }
    /// Single shell tool call whose parsed command is `true` (via ToolBridge).
    async fn is_run_true_step(
        &self,
        tool_calls: &[xai_grok_sampling_types::conversation::ToolCall],
    ) -> bool {
        let [tc] = tool_calls else {
            return false;
        };
        let Ok(args) = serde_json::from_str::<serde_json::Value>(tc.arguments.as_ref()) else {
            return false;
        };
        let Ok(input) = self.tool_bridge_handle().try_parse(&tc.name, args).await else {
            return false;
        };
        match input {
            ToolInput::Bash(b) => command_is_true(&b.command),
            _ => false,
        }
    }
    async fn persist_live_usage(&self) {
        let Some(signals) = self.signals_handle().snapshot().await else {
            return;
        };
        if signals.turn_count == 0 {
            return;
        }
        let Ok(ledger) = self.chat_state_handle.try_get_session_usage().await else {
            tracing::warn!(
                turn_number = signals.turn_count,
                "failed to snapshot session usage for persist"
            );
            return;
        };
        let (respond_to, ack) = oneshot::channel();
        if self
            .notifications
            .persistence_tx
            .send(PersistenceMsg::UsageTurn {
                turn_number: signals.turn_count,
                live: crate::session::usage_file::UsageSummary::from_ledger(&ledger),
                respond_to,
            })
            .is_err()
        {
            return;
        }
        if let Ok(Err(e)) = ack.await {
            tracing::warn!(?e, "session usage persist failed");
        }
    }
    /// Shared round-completion bookkeeping (plan cleanup, cancel-streak reset, token sums, feedback prompt).
    /// Runs identically for the native and StructuredOutput-tool completion paths.
    /// The turn-end snapshot is taken once per turn after the last round (`take_completed_turn_snapshot`), and the analytics delta posts from the turn's terminal.
    async fn finalize_turn_bookkeeping(
        &self,
        req_id: &str,
        round: TurnSpanTotals,
        turn_sampling: &mut TurnSampling,
    ) {
        self.emit_turn_end_plan_cleanup().await;
        self.signals_handle().record_turn_complete();
        turn_sampling.fold(round);
        if let Some(request) = self
            .feedback_manager
            .maybe_request_feedback(Some(req_id.to_string()))
            .await
        {
            self.send_feedback_notification(request).await;
        }
    }
    /// The completed turn's one turn-end snapshot, stamped with its token sums for the turn
    /// upload; the terminal posts it as the analytics delta. `None` when the signals actor is
    /// shut down.
    pub(super) async fn take_completed_turn_snapshot(
        &self,
        sampling: &TurnSampling,
    ) -> Option<TurnDeltaSnapshot> {
        let mut snapshot = self.signals_handle().take_turn_end_snapshot().await?;
        snapshot.turn_input_tokens = sampling.input_tokens;
        snapshot.turn_output_tokens = sampling.output_tokens;
        snapshot.turn_cached_input_tokens = sampling.cache_read_tokens;
        self.apply_prompt_modes_to_snapshot(&mut snapshot);
        Some(snapshot)
    }
    /// Persist the turn-end `snapshot` and post it as the turn's analytics delta.
    /// `None` (signals actor shut down) posts nothing.
    pub(super) async fn report_turn_delta(
        &self,
        req_id: &str,
        snapshot: Option<&TurnDeltaSnapshot>,
        turn_duration_ms: Option<u64>,
        turn_outcome: prod_mc_cli_chat_proxy_types::feedback_types::TurnOutcome,
    ) {
        if let Some(snap) = snapshot {
            for pr in &snap.delta.prs_created_this_turn {
                xai_grok_telemetry::session_ctx::log_event(xai_grok_telemetry::events::PrCreated {
                    source: pr.source,
                    had_commit_in_session: pr.had_commit_in_session,
                });
            }
            let _ = self
                .notifications
                .persistence_tx
                .send(PersistenceMsg::Signals(snap.current.clone()));
        }
        self.feedback_manager
            .send_turn_delta_with_snapshot(
                snapshot,
                Some(req_id.to_string()),
                turn_duration_ms.map(|ms| i64::try_from(ms).unwrap_or(i64::MAX)),
                turn_outcome,
            )
            .await;
    }
    /// Emitted whether or not the reminder is armed, so cohorts compare on identical properties.
    /// Runs at turn end and when a cancel aborts the turn task (under the state lock, before a
    /// replacement turn can be promoted); a second call after `finish_turn` is a no-op.
    pub(super) fn emit_long_reasoning_turn_event(&self) {
        let tally = self.long_reasoning_turn_state.lock().finish_turn();
        if tally.model_calls == 0 {
            return;
        }
        let policy = self.long_reasoning_reminder;
        xai_grok_telemetry::session_ctx::log_session_event(
            crate::agent::session_metrics::LongReasoningReminderTurn {
                session_id: self.session_info.id.0.to_string(),
                turn_number: tally.turn_number,
                enabled: policy.enabled,
                threshold_tokens: policy.tokens,
                delay: policy.delay,
                model_calls: tally.model_calls,
                reasoning_tokens: tally.reasoning_tokens,
                completion_tokens: tally.completion_tokens,
                max_call_reasoning_tokens: tally.max_call_reasoning_tokens,
                long_calls: tally.long_calls,
                reminders_fired: tally.reminders_fired,
                model: tally.model,
            },
        );
    }
    async fn process_conversation_turn(
        self: &Arc<Self>,
        req_id: &str,
        trace_gcs_config: Option<crate::session::repo_changes::TraceExportConfig>,
        artifact_tracker: Option<&crate::upload::manifest::ArtifactTracker>,
        json_schema: Option<serde_json::Value>,
        salvage: &mut super::length_salvage::LengthSalvage,
        turn_sampling: &mut TurnSampling,
    ) -> Result<TurnOutcome, acp::Error> {
        let result = self
            .process_conversation_turn_inner(
                req_id,
                trace_gcs_config,
                artifact_tracker,
                json_schema,
                salvage,
                turn_sampling,
            )
            .await;
        self.turn_phases.emit_pending_latency();
        result
    }
    #[tracing::instrument(
        name = "session.process_conversation_turn",
        skip_all,
        err,
        fields(
            session_id = %self.session_info.id.0,
            model_id,
            turn_tool_count,
            turn_model_calls,
            input_tokens = tracing::field::Empty,
            output_tokens = tracing::field::Empty,
            cache_read_tokens = tracing::field::Empty,
            stop_reason = tracing::field::Empty,
            response.has_tool_call = tracing::field::Empty,
            last_sample.stop_reason = tracing::field::Empty,
            last_sample.has_tool_call = tracing::field::Empty,
            last_sample.output_tokens = tracing::field::Empty,
            request_id = tracing::field::Empty,
            ttft_ms = tracing::field::Empty,
            mcp_server.name = tracing::field::Empty,
            mcp_tool.name = tracing::field::Empty,
            agent.name = tracing::field::Empty,
            skill.name = tracing::field::Empty,
            query_source = tracing::field::Empty,
            effort = tracing::field::Empty,
            attempt = tracing::field::Empty,
            parent_agent_id = tracing::field::Empty,
        )
    )]
    async fn process_conversation_turn_inner(
        self: &Arc<Self>,
        req_id: &str,
        trace_gcs_config: Option<crate::session::repo_changes::TraceExportConfig>,
        artifact_tracker: Option<&crate::upload::manifest::ArtifactTracker>,
        json_schema: Option<serde_json::Value>,
        salvage: &mut super::length_salvage::LengthSalvage,
        turn_sampling: &mut TurnSampling,
    ) -> Result<TurnOutcome, acp::Error> {
        self.process_conversation_turn_inner_with_native_preparer(
            req_id,
            trace_gcs_config,
            artifact_tracker,
            json_schema,
            salvage,
            turn_sampling,
            None,
        )
        .await
    }

    #[cfg(test)]
    pub(super) async fn process_conversation_turn_for_native_history_test(
        self: &Arc<Self>,
        req_id: &str,
        trace_gcs_config: Option<crate::session::repo_changes::TraceExportConfig>,
        artifact_tracker: Option<&crate::upload::manifest::ArtifactTracker>,
        json_schema: Option<serde_json::Value>,
        salvage: &mut super::length_salvage::LengthSalvage,
        turn_sampling: &mut TurnSampling,
        prepare: &mut dyn FnMut(
            &mut ConversationRequest,
            &xai_chat_state::RequestTransportBinding,
        ) -> Result<(), acp::Error>,
    ) -> Result<TurnOutcome, acp::Error> {
        let result = self
            .process_conversation_turn_inner_with_native_preparer(
                req_id,
                trace_gcs_config,
                artifact_tracker,
                json_schema,
                salvage,
                turn_sampling,
                Some(prepare),
            )
            .await;
        self.turn_phases.emit_pending_latency();
        result
    }

    /// Project a deferred mid-turn switch, then build the bound request.
    /// The consume and `build_request_with_binding` stay in this one production
    /// function. Send-path tests call it; they do not project on their own.
    pub(super) async fn build_turn_request_with_binding(
        &self,
        tool_candidates: xai_chat_state::NativeToolCandidates,
        memory_reminder: Option<String>,
        persist_memory_reminder: bool,
        trace: Option<Box<dyn crate::sampling::TraceContext>>,
        conv_id: String,
        req_id: String,
    ) -> Option<(
        xai_grok_sampling_types::ConversationRequest,
        xai_chat_state::RequestTransportBinding,
    )> {
        // h1: project a mid-turn switch before this build reads history.
        self.project_pending_switch_if_armed().await;
        self.chat_state_handle
            .build_request_with_binding(
                tool_candidates,
                memory_reminder,
                persist_memory_reminder,
                trace,
                conv_id,
                req_id,
            )
            .await
    }

    async fn process_conversation_turn_inner_with_native_preparer(
        self: &Arc<Self>,
        req_id: &str,
        trace_gcs_config: Option<crate::session::repo_changes::TraceExportConfig>,
        artifact_tracker: Option<&crate::upload::manifest::ArtifactTracker>,
        json_schema: Option<serde_json::Value>,
        salvage: &mut super::length_salvage::LengthSalvage,
        turn_sampling: &mut TurnSampling,
        mut prepare: Option<NativeRequestPreparer<'_>>,
    ) -> Result<TurnOutcome, acp::Error> {
        *self.current_turn_span_id.lock() = tracing::Span::current().id();
        struct ClearTurnSpanId<'a>(&'a parking_lot::Mutex<Option<tracing::Id>>);
        impl Drop for ClearTurnSpanId<'_> {
            fn drop(&mut self) {
                *self.0.lock() = None;
            }
        }
        let _clear_turn_span_id = ClearTurnSpanId(&self.current_turn_span_id);
        struct ReleaseAnswerWindowGuard<'a> {
            chat_state_handle: &'a xai_chat_state::ChatStateHandle,
            opened_call_ids: Vec<String>,
        }
        impl ReleaseAnswerWindowGuard<'_> {
            fn track_call_ids(&mut self, ids: impl IntoIterator<Item = String>) {
                for id in ids {
                    if !self.opened_call_ids.iter().any(|existing| existing == &id) {
                        self.opened_call_ids.push(id);
                    }
                }
            }
            fn mark_answered(&mut self, call_id: &str) {
                self.opened_call_ids.retain(|existing| existing != call_id);
            }
        }
        impl Drop for ReleaseAnswerWindowGuard<'_> {
            fn drop(&mut self) {
                if !self.opened_call_ids.is_empty() {
                    // F1 scoped release: send ONLY the call_ids this turn opened and
                    // did not yet answer so a late drop from an aborted turn can never
                    // close a subsequent turn's live answer window.
                    let call_ids = std::mem::take(&mut self.opened_call_ids);
                    self.chat_state_handle.release_answer_window(call_ids);
                }
            }
        }
        let mut release_answer_window = ReleaseAnswerWindowGuard {
            chat_state_handle: &self.chat_state_handle,
            opened_call_ids: Vec::new(),
        };
        let mut native_owner_guard: Option<xai_chat_state::NativeHistoryOwnerGuard> = None;
        let conv_turn_start = std::time::Instant::now();
        let conv_turn_clock = DualClock::now();
        let turn_phases = self.turn_phases.clone();
        turn_phases.start();
        self.maybe_refresh_model_metadata_on_resume().await;
        self.maybe_compact_on_model_switch().await?;
        self.chat_state_handle
            .record_turn_start(chrono::Utc::now().timestamp_millis());
        {
            let span = tracing::Span::current();
            if let Some(agent) = self.active_agent_type.lock().clone() {
                span.record("agent.name", agent.as_str());
            }
            if let Some(skill) = self.active_skill.lock().clone() {
                span.record("skill.name", skill.as_str());
            }
            span.record(
                "query_source",
                if self.startup_hints.is_subagent {
                    "subagent"
                } else {
                    "main"
                },
            );
            if let Some(parent) = self.startup_hints.parent_session_id.as_deref() {
                span.record("parent_agent_id", parent);
            }
        }
        let sampling_config = self.chat_state_handle.get_sampling_config().await;
        if let Some(cfg) = sampling_config.as_ref() {
            let span = tracing::Span::current();
            span.record("model_id", cfg.model.as_str());
            if let Some(effort) = cfg.reasoning_effort {
                span.record("effort", effort.as_ref());
            }
        }
        let mut prompt_timing = Some(crate::session::prompt_timing::PromptTiming::start());
        let tool_prep_start = std::time::Instant::now();
        let (tool_definitions, prepared_tools, mcp_wait_ms) = if self.forked_tool_override.is_none()
        {
            let (prepared, wait_ms) = self.prepare_native_tool_candidates_timed().await;
            (prepared.builtin_defs.clone(), Some(prepared), wait_ms)
        } else {
            let (definitions, wait_ms) = self.prepare_tool_definitions_timed().await;
            (definitions, None, wait_ms)
        };
        let total_prep_ms = tool_prep_start.elapsed().as_millis() as u64;
        self.maybe_inject_mcp_connecting_reminder().await;
        self.maybe_inject_mcp_reminder().await;
        if let Some(ref mut pt) = prompt_timing {
            pt.record_tool_prep(mcp_wait_ms, total_prep_ms);
        }
        xai_grok_telemetry::unified_log::info(
            "shell.turn.tool_prep_done",
            Some(self.session_info.id.0.as_ref()),
            Some(serde_json::json!({
                "tool_count": tool_definitions.len(),
                "mcp_wait_ms": mcp_wait_ms,
                "total_prep_ms": total_prep_ms,
                "elapsed_since_turn_start_ms": conv_turn_start.elapsed().as_millis() as u64,
            })),
        );
        if let Some(ref gcs_config) = trace_gcs_config {
            let gcs_cfg = gcs_config.clone();
            let tool_defs = tool_definitions.clone();
            let manifest_clone = artifact_tracker.cloned();
            let auth_manager = self.auth_manager.clone();
            tokio::spawn(async move {
                crate::upload::trace::upload_tool_definitions(
                    gcs_cfg,
                    auth_manager,
                    &tool_defs,
                    manifest_clone.as_ref(),
                )
                .await;
            });
        }
        self.record_turn_model().await;
        let mut metrics_drop_guard = TurnMetrics::new();
        let mut turn_tools_called: Vec<String> = Vec::new();
        let mut tool_turn_count: usize = 1;
        let mut loop_index: u32 = 0;
        let mut stale_history_race_retries: u32 = 0;
        let mut stale_history_durable_retries: u32 = 0;
        let mut stored_native_requirement: Option<
            xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement,
        > = None;
        let mut prompt_start_item_len: Option<usize> = None;
        let mut identical_tool_calls = IdenticalToolCallRun::default();
        let mut todo_gate_fires: u32 = 0;
        let mut discovery_searches_without_progress: u32 = 0;
        let mut discovery_followups_without_progress: u32 = 0;
        let mut discovery_pause_reminded: bool = false;
        // Committed provider outputs and harness answers share the same per-call guard.
        let mut answered_discovery_call_ids: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        let mut length_salvage_streak = LengthSalvageStreak::default();
        let mut auth_retry_schedule = AuthRetrySchedule::new();
        let mut rate_limit_waits = self.rate_limit_wait_budget(
            sampling_config
                .as_ref()
                .and_then(|config| config.rate_limit_retry_threshold),
        );
        let mut transient_retry_attempts: u32 = 0;
        let transient_retry_enabled = self.transient_retry_enabled;
        let mut turn_span_totals = TurnSpanTotals::default();
        let mut structured_output_retries: u32 = 0;
        let mut media_gen_resamples: u32 = 0;
        let structured_output_validator = json_schema.as_ref().map(|schema| {
            jsonschema::validator_for(schema).map_err(|e| format!("invalid output schema: {e}"))
        });
        let schema_ok = matches!(structured_output_validator, Some(Ok(_)));
        let native_backend = if json_schema.is_some() {
            match self.chat_state_handle.get_sampling_config().await {
                Some(c) => c.api_backend.supports_native_schema(),
                None => {
                    tracing::warn!(
                        "structured output: no sampling config; using StructuredOutput tool"
                    );
                    false
                }
            }
        } else {
            false
        };
        let structured_output_native = schema_ok && native_backend;
        let structured_output_tool = schema_ok && !native_backend;
        if structured_output_tool {
            self.push_system_reminder(
                "A response schema is required. After any tool use, call the \
                 `StructuredOutput` tool exactly once with your final answer as its \
                 arguments; do not return the answer as text.",
            );
        }
        loop {
            self.emit_event(crate::session::events::Event::LoopStarted { loop_index });
            loop_index += 1;
            if identical_tool_calls.run_len >= identical_tool_calls.hard_stop_threshold() {
                let run_len = identical_tool_calls.run_len;
                let tool_name = identical_tool_calls.tool_name.clone();
                let true_noop = identical_tool_calls.is_true_noop_run;
                let problematically_repeating = identical_tool_calls.is_problematically_repeating();
                tracing::warn!(
                    session_id = %self.session_info.id,
                    tool_name = %tool_name,
                    run_len,
                    true_noop,
                    "action stationarity: ending turn after repeated identical tool calls"
                );
                xai_grok_telemetry::unified_log::warn(
                    "shell.turn.action_stationarity_stop",
                    Some(self.session_info.id.0.as_ref()),
                    Some(serde_json::json!({
                        "loop_index": loop_index,
                        "tool_name": tool_name,
                        "run_len": run_len,
                        "true_noop": true_noop,
                        "problematically_repeating": problematically_repeating,
                    })),
                );
                xai_grok_telemetry::session_ctx::log_event(
                    xai_grok_telemetry::events::ActionStationarityStop {
                        true_noop,
                        problematically_repeating,
                        run_len,
                        tool_name: tool_name.clone(),
                    },
                );
                self.finalize_turn_bookkeeping(
                    req_id,
                    std::mem::take(&mut turn_span_totals),
                    turn_sampling,
                )
                .await;
                return Ok(TurnOutcome::StationarityEnded);
            }
            if identical_tool_calls.take_nudge() {
                let run_len = identical_tool_calls.run_len;
                let tool_name = identical_tool_calls.tool_name.clone();
                let problematically_repeating = identical_tool_calls.is_problematically_repeating();
                tracing::warn!(
                    session_id = %self.session_info.id,
                    tool_name = %tool_name,
                    run_len,
                    "action stationarity: nudging model to break repeated identical tool calls"
                );
                xai_grok_telemetry::unified_log::warn(
                    "shell.turn.action_stationarity_nudge",
                    Some(self.session_info.id.0.as_ref()),
                    Some(serde_json::json!({
                        "loop_index": loop_index,
                        "tool_name": tool_name,
                        "run_len": run_len,
                        "problematically_repeating": problematically_repeating,
                    })),
                );
                xai_grok_telemetry::session_ctx::log_event(
                    xai_grok_telemetry::events::ActionStationarityNudge {
                        problematically_repeating,
                        run_len,
                        tool_name: tool_name.clone(),
                    },
                );
                let reminder = self
                    .tool_bridge_handle()
                    .render_prompt(
                        ACTION_STATIONARITY_NUDGE_TEMPLATE,
                        &serde_json::json!({
                            "tool_name": tool_name,
                            "run_len": run_len,
                        }),
                    )
                    .await
                    .unwrap_or_else(|| ACTION_STATIONARITY_NUDGE_TEMPLATE.to_string());
                self.hold_or_push_user_item(
                    wrap_in_reminder_tag(&reminder, "system-reminder"),
                    super::interjection::HeldSource::StationarityReminder,
                )
                .await?;
            }
            if !salvage.awaiting_continuation() {
                self.drain_interjections_at_safe_point().await;
                self.flush_skills_at_native_safe_point().await;
                self.inject_pending_monitor_events().await;
            }
            let native_inputs_held = self.native_inputs_held().await;
            let memory_reminder = if native_inputs_held {
                None
            } else {
                self.memory_for_build(salvage.awaiting_continuation()).await
            };
            if memory_reminder.is_some() {
                self.memory
                    .injection_count
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                tracing::info!(
                    target: xai_grok_telemetry::memory_log::TARGET,
                    "MEMORY_INJECT: first-turn memory context injected"
                );
            }
            let memory_reminder = memory_reminder.flatten();
            if !native_inputs_held && !salvage.awaiting_continuation() {
                self.maybe_inject_mcp_reminder().await;
            }
            let turn_parked = if self.uncharged_401_park_enabled && auth_retry_schedule.is_parked()
            {
                TurnParkState::Parked
            } else {
                TurnParkState::Fresh
            };
            if self.tool_context.task_output_token_budget.is_none()
                && !turn_parked.is_parked()
                && self.two_pass_active()
                && !self.compaction.prefire.has_cache()
                && self.should_prefire_two_pass().await
                && self.compaction.prefire.try_begin()
            {
                let actor = std::sync::Arc::clone(self);
                let handle = tokio::task::spawn_local(async move {
                    actor.run_prefire_pass1().await;
                });
                self.compaction.prefire.set_handle(handle);
            }
            if self.tool_context.task_output_token_budget.is_none() && !turn_parked.is_parked() {
                self.refresh_token_if_expired().await;
            }
            // kp-bud D1: reconcile a landed
            // projection that is still pending before the pre-sampling compaction and the top
            // budget gate, so they see the history registration would adopt and the turn is not
            // refused later by the refuse-only gate when one compaction would fit.
            self.reconcile_pending_projection_before_compaction().await;
            let mut compaction_ran = false;
            if self.tool_context.task_output_token_budget.is_none()
                && !turn_parked.is_parked()
                && !salvage.awaiting_continuation()
                && let Some(trigger_info) = self.check_auto_compact_needed().await
            {
                compaction_ran = true;
                if let Err(e) = self.run_compact_only(trigger_info, false).await {
                    tracing::error!(error = %e, "Pre-sampling auto-compaction failed");
                    if Self::is_auth_compact_error(&e) {
                        return Err(self.surface_compact_auth_failure(e).await);
                    }
                }
            }
            // kp-bud (c): the budget gate before every sample. The tool-loop preflight and every
            // re-sample `continue` back here, so no sample skips it.
            self.budget_gate_before_sample(
                !compaction_ran
                    && self.tool_context.task_output_token_budget.is_none()
                    && !turn_parked.is_parked()
                    && !salvage.awaiting_continuation(),
            )
            .await?;
            let due_reminder = {
                let mut state = self.long_reasoning_turn_state.lock();
                if salvage.awaiting_continuation() {
                    state.defer_due_reminder(self.long_reasoning_reminder);
                    None
                } else {
                    state.take_due_reminder(self.long_reasoning_reminder)
                }
            };
            if let Some(long_call_tokens) = due_reminder {
                xai_grok_telemetry::unified_log::info(
                    "shell.turn.long_reasoning_reminder",
                    Some(self.session_info.id.0.as_ref()),
                    Some(serde_json::json!({
                        "loop_index": loop_index,
                        "reasoning_tokens": long_call_tokens,
                        "threshold": self.long_reasoning_reminder.tokens,
                        "delay": self.long_reasoning_reminder.delay,
                    })),
                );
                self.push_system_reminder(crate::session::long_reasoning_reminder::REMINDER);
            }
            let backend_search_active = self.backend_search_active();
            tracing::debug!(
                backend_search_active,
                "backend_search: turn tool resolution"
            );
            let structured_schema = structured_output_tool
                .then(|| json_schema.clone())
                .flatten();
            let bridge = self.agent.borrow().tool_bridge().clone();
            let messaging_grant = if bridge
                .read_resource::<
                    xai_grok_tools::implementations::grok_build::task::types::AgentMessageSenderResource,
                >()
                .await
                .is_some()
                && bridge
                    .tool_for_kind(xai_grok_tools::types::tool::ToolKind::ActiveAgentMessage)
                    .await
                    .is_some()
            {
                child_tool_projection::ChildMessagingGrant::Granted
            } else {
                child_tool_projection::ChildMessagingGrant::Ungranted
            };
            let bridge_projection = self.bridge_projection_for_turn(
                prepared_tools.as_ref(),
                structured_schema.clone(),
                messaging_grant,
            );
            let effective_tools = bridge_projection.as_ref().map_or_else(
                || {
                    self.tool_candidates_for_turn(
                        xai_chat_state::NativeToolCandidates::builtins_only(
                            self.turn_base_tool_specs(&tool_definitions),
                        ),
                        structured_schema,
                    )
                },
                BridgeDeclarationProjection::candidates,
            );
            #[cfg(test)]
            let effective_tools = match super::switch_projection::PRIMARY_CANDIDATES_OVERRIDE
                .with(|slot| slot.borrow().clone())
            {
                Some(specs) => effective_tools.map_specs(|_| specs.clone()),
                None => effective_tools,
            };
            #[cfg(test)]
            let n3_candidates: Vec<String> = effective_tools
                .specs()
                .iter()
                .map(|spec| spec.name.clone())
                .collect();
            // waj2-U8: one capture per fresh bound request, from the single
            // production selector, attached AFTER the transforms so a fork
            // replacement or appended structured output can never drop it.
            // A StaleHistory retry reuses this value. It does not call the selector again.
            // The Messages bridge strip is above the selector, so the stored mode
            // and the request admission share the post-strip surface
            // (apex-harness ruling 1, amended by ruling 4).
            let backend = sampling_config.as_ref().map_or(
                xai_grok_sampling_types::ApiBackend::ChatCompletions,
                |cfg| cfg.api_backend.clone(),
            );
            let supports_search_tool = sampling_config
                .as_ref()
                .is_some_and(|cfg| cfg.supports_search_tool);
            let tool_search_mode = sampling_config
                .as_ref()
                .map_or(xai_grok_sampling_types::ToolSearchMode::Off, |cfg| {
                    cfg.tool_search
                });
            let strip_names = super::switch_projection::messages_bridge_strip_names(
                &backend,
                supports_search_tool,
                tool_search_mode,
            );
            let effective_tools = if strip_names.is_empty() {
                effective_tools
            } else {
                effective_tools.without_names(strip_names)
            };
            let native_requirement = if let Some(stored) = stored_native_requirement {
                stored
            } else {
                // Demote is a production selector input (ruling 4). A
                // HISTORY_S3 force stays as forced, including Selected over an
                // unadmitted request. The shared vote is the one every
                // re-deriving site uses (n9).
                // `effective_tools` was already stripped above so the bound build sees the
                // post-strip surface; `vote_native_history` runs the same strip again so
                // every caller shares one helper. The second pass is an idempotent no-op.
                let vote = super::switch_projection::vote_native_history(
                    &backend,
                    supports_search_tool,
                    tool_search_mode,
                    effective_tools.specs(),
                    |spec| spec.name.as_str(),
                );
                let requirement = self.settle_native_mode(vote).await;
                stored_native_requirement = Some(requirement);
                requirement
            };
            #[cfg(test)]
            let native_requirement = if super::switch_projection::FORCE_STORED_SELECTED_FOR_UNADMITTED_CHECK
                .try_with(|_| ())
                .is_ok()
            {
                stored_native_requirement = Some(
                    xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::Selected,
                );
                xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::Selected
            } else {
                native_requirement
            };
            let native_entry = match native_requirement {
                xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::Inactive => {
                    // Explicit Inactive needs no owner wait; the caller keeps this
                    // value and never infers the mode from the returned preparation.
                    xai_chat_state::NativeHistoryEntry::send_only(native_requirement)
                }
                xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::Selected => {
                    if native_owner_guard.is_none() {
                        #[cfg(test)]
                        let supplied = super::switch_projection::HISTORY_S3_TEST_DOMAIN.try_with(Clone::clone).ok();
                        #[cfg(not(test))]
                        let supplied: Option<xai_grok_sampling_types::conversation::native_search_history::NativeReplayDomain> = None;
                        let target = match supplied {
                            Some(target) => target,
                            None => {
                                let config = self.chat_state_handle.get_sampling_config().await.ok_or_else(|| crate::sampling::error::local_error("native_history_binding_unknown", "Selected history requires independently supplied nonsecret target facts"))?;
                                super::switch_projection::production_native_replay_domain(&config).ok_or_else(|| crate::sampling::error::local_error("native_history_binding_unknown", "Selected history requires independently supplied nonsecret target facts"))?
                            }
                        };
                        native_owner_guard = Some(self.chat_state_handle.register_native_history_owner(
                            self.session_id_string(), req_id.to_owned(), target,
                            xai_grok_sampling_types::conversation::native_search_history::NativeProjectionOwner::OwningPrimary,
                            self.session_turn_active.clone(),
                        ).await.map_err(|reason| {
                            xai_grok_telemetry::unified_log::warn(
                                "shell.native_history.refused",
                                Some(self.session_info.id.0.as_ref()),
                                Some(serde_json::json!({
                                    "site": "register_owner",
                                    "branch": "native_history_owner_refused",
                                    "reason": format!("{reason:?}"),
                                })),
                            );
                            crate::sampling::error::local_error(
                                "native_history_owner_refused",
                                format!(
                                    "native owner refused: {reason:?}; run /compact to resync native history from disk without starting a new session"
                                ),
                            )
                        })?);
                    }
                    xai_chat_state::NativeHistoryEntry::captured(native_requirement,
                        xai_chat_state::NativeHistoryEntryIntent::OwningPrimary(native_owner_guard.as_ref().ok_or_else(|| crate::sampling::error::local_error("native_history_owner_missing", "native owner guard is missing"))?.token()))
                }
            };
            let effective_tools = effective_tools
                .with_history_entry(native_entry.clone())
                .map_err(|_| {
                    crate::sampling::error::local_error(
                        "native_history_capture_conflict",
                        "tool candidates already carried a history entry",
                    )
                })?;
            #[cfg(test)]
            if super::switch_projection::CLEAR_SST_BEFORE_BOUND_BUILD
                .try_with(|_| ())
                .is_ok()
            {
                // Same model and backend; only the catalog search flag flips.
                // The stored mode already read the pre-flip snapshot.
                if let Some(mut cfg) = self.chat_state_handle.get_sampling_config().await {
                    cfg.supports_search_tool = false;
                    self.chat_state_handle.update_sampling_config(cfg);
                    let _ = self.chat_state_handle.get_sampling_config().await;
                }
            }
            // kp-bud (c): registration can reconcile a pending projection and grow memory; check
            // the budget again on the history this request is built from (refuse-only).
            self.budget_gate_before_sample(false).await?;
            let build_req_start = std::time::Instant::now();
            let build_request_span =
                xai_grok_telemetry::region::Region::from_span(tracing::info_span!(
                    "turn.build_request",
                    build_request_ms = tracing::field::Empty,
                    item_count = tracing::field::Empty,
                ));
            let (request, mut binding) = self
                .build_turn_request_with_binding(
                    effective_tools,
                    memory_reminder,
                    self.memory.is_enabled(),
                    trace_gcs_config
                        .clone()
                        .map(|cfg| -> Box<dyn crate::sampling::TraceContext> {
                            Box::new(crate::sampling::ConversationRequestTrace {
                                gcs_config: cfg,
                                artifact_tracker: artifact_tracker.cloned(),
                            })
                        }),
                    self.session_info.id.to_string(),
                    req_id.to_owned(),
                )
                .await
                .ok_or_else(|| {
                    crate::sampling::error::local_error(
                        "native_history_build_refused",
                        "bound build refused (mailbox closed or missing history entry)",
                    )
                })?;
            // The caller-owned explicit-Inactive/no-plan adapter: absence of a
            // preparation is never a mode decision, and only a Selected caller
            // with nothing prepared is a genuine inconsistency.
            super::switch_projection::native_history_inactive_adapter(
                &native_entry,
                request.native_bound_preparation.as_ref(),
            )
            .map_err(|_| {
                crate::sampling::error::local_error(
                    "native_history_preparation_missing",
                    "Selected bound build returned no preparation",
                )
            })?;
            #[cfg(test)]
            super::switch_projection::BOUND_BUILD_COUNT.with(|count| count.set(count.get() + 1));
            #[cfg(test)]
            self.observe_outer_bound_build(&request, &binding).await;
            // Selected implies the bound request is admitted. A miss is a defect:
            // one typed refusal, and the race/durable arms do not match it
            // (apex-harness ruling 1 step 3).
            if !super::switch_projection::history_s3_forced()
                && native_requirement
                    == xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::Selected
                && !request
                    .search_admission
                    .is_some_and(xai_grok_sampling_types::SearchAdmission::admitted)
            {
                super::switch_projection::log_native_history_defect(
                    "native history defect: Selected turn is not admitted",
                );
                return Err(crate::sampling::error::local_error(
                    "native_history_selected_unadmitted",
                    "native history defect: Selected turn is not admitted",
                ));
            }
            let recovery_policy = NativeMcpRecoveryPolicy::for_bound_request(
                &binding.config.api_backend,
                request.search_admission,
            );
            build_request_span.span().record(
                "build_request_ms",
                build_req_start.elapsed().as_millis() as i64,
            );
            build_request_span
                .span()
                .record("item_count", request.items.len() as i64);
            build_request_span.close();
            xai_grok_telemetry::unified_log::debug(
                "shell.turn.build_request_done",
                Some(self.session_info.id.0.as_ref()),
                Some(serde_json::json!({
                    "build_request_ms": build_req_start.elapsed().as_millis() as u64,
                    "loop_index": loop_index,
                })),
            );
            let mut request = request;
            request.x_grok_session_id = Some(self.session_info.id.to_string());
            request.x_grok_turn_idx =
                Some(self.chat_state_handle.get_prompt_index().await.to_string());
            request.x_grok_agent_id = Some(xai_grok_telemetry::id::agent_id());
            request.x_grok_transient_retry =
                (transient_retry_attempts > 0).then(|| transient_retry_attempts.to_string());
            if request.x_grok_deployment_id.is_none() {
                request.x_grok_deployment_id =
                    xai_grok_cloud_config::managed_config::resolve_deployment_id(
                        xai_grok_cloud_config::managed_config::resolve_deployment_key().as_deref(),
                    );
            }
            if structured_output_native {
                request.json_schema = json_schema.clone();
            }
            request.hosted_tools = self.hosted_tools_for_turn();
            let selected_functions = request.tools.len();
            if let Some(projection) = &bridge_projection {
                self.project_bound_bridge_declarations_stored(
                    &mut request,
                    &binding,
                    projection,
                    native_requirement,
                )
                .map_err(crate::sampling::error::map_sampling_err_to_acp)?;
                // After the identity check: an admitted Responses row declares
                // its MCP tools deferred so tool_search can name a callable tool.
                // Eligible Codex+Server rows emit typed `namespace` params instead,
                // so never re-insert dropped MCP members there.
                if binding.config.api_backend == xai_grok_sampling_types::ApiBackend::Responses
                    && !binding.config.mcp_namespace_defer_eligible()
                    && request
                        .search_admission
                        .is_some_and(xai_grok_sampling_types::SearchAdmission::admitted)
                {
                    for spec in projection.responses_deferred_mcp_specs() {
                        if request.tools.iter().any(|tool| tool.name == spec.name) {
                            continue;
                        }
                        request.tools.push(spec);
                    }
                }
            }
            // Defense-in-depth post-projection strip: `effective_tools` was already
            // stripped before the bound build, and this retain guarantees bridge
            // projection cannot re-expose stripped bridge tools on admitted Messages.
            // Uses the single C5 predicate (`messages_bridge_strip_names`): Messages
            // Server strips `search_tool` + `use_tool`; Messages Client (M2) strips
            // `use_tool` only and keeps `search_tool`.
            if binding.config.api_backend == xai_grok_sampling_types::ApiBackend::Messages
                && request
                    .search_admission
                    .is_some_and(xai_grok_sampling_types::SearchAdmission::admitted)
            {
                let strip_names = super::switch_projection::messages_bridge_strip_names(
                    &binding.config.api_backend,
                    binding.config.supports_search_tool,
                    binding.config.tool_search,
                );
                if !strip_names.is_empty() {
                    request
                        .tools
                        .retain(|tool| !strip_names.contains(&tool.name.as_str()));
                }
            }
            #[cfg(test)]
            super::switch_projection::PRIMARY_NATIVE_SELECTIONS.with(|log| {
                log.borrow_mut()
                    .push(super::switch_projection::PrimaryNativeSelection {
                        requirement: native_requirement,
                        candidates: n3_candidates.clone(),
                        request_tools: request.tools.iter().map(|tool| tool.name.clone()).collect(),
                    })
            });
            self.persist_tool_definitions_artifact(&request.tools).await;
            #[cfg(test)]
            super::native_messages_replay_tests::k2_u5_observe_bound(&request, &binding);
            if native_requirement == xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::Inactive {
                self.publish_bound_projection(&request, &binding, selected_functions).await;
            }
            // ANTHROPIC-WIRE-2 (cut 4): once the escalation fired, every
            // continuation sample carries the bumped cap — max(64K, the
            // alias-aware R5 table row). Applied BEFORE the workflow
            // output-token clamp so the clamp still wins when set.
            if let Some(target) = salvage.escalation_target()
                && salvage.escalated()
            {
                request.max_output_tokens = Some(
                    request
                        .max_output_tokens
                        .map_or(target, |cap| cap.max(target)),
                );
            }
            let effective_cap = self
                .tool_context
                .clamp_task_model_request(request.max_output_tokens)
                .map_err(|message| {
                    crate::sampling::error::local_error("max_output_tokens_clamp_failed", message)
                })?;
            salvage.note_sample_cap(effective_cap);
            request.max_output_tokens = effective_cap;
            if salvage.enabled() {
                request.length_policy = xai_grok_sampling_types::LengthPolicy::CompletePartial;
            }
            if native_requirement == xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::Selected {
                #[cfg(test)]
                if let Ok(Some(action)) = super::switch_projection::NATIVE_HISTORY_BEFORE_FINALIZE
                    .try_with(|slot| slot.borrow_mut().pop_front())
                {
                    use super::switch_projection::NativeHistoryBeforeFinalize;
                    match action {
                        NativeHistoryBeforeFinalize::AppendUser(text) => {
                            self.chat_state_handle
                                .push_user_message_and_ack(ConversationItem::user(text))
                                .await;
                        }
                        NativeHistoryBeforeFinalize::DivergeCheckpoint => {
                            let _ = self
                                .chat_state_handle
                                .diverge_native_checkpoint_from_disk()
                                .await;
                        }
                        NativeHistoryBeforeFinalize::LandTimedOutWrite => {
                            self.chat_state_handle
                                .land_timed_out_native_write()
                                .await
                                .expect(
                                    "timed-out native write lands while the authority digest stays set",
                                );
                        }
                        NativeHistoryBeforeFinalize::RewriteRequestItems => {
                            request
                                .items
                                .push(ConversationItem::user("skew rewrite after seal"));
                        }
                        NativeHistoryBeforeFinalize::AppendClientDiscovery => {
                            let item = ConversationItem::Discovery {
                                item: xai_grok_sampling_types::conversation::tool_search::ToolSearchItem::from_wire(
                                    serde_json::json!({
                                        "type": "tool_search_call",
                                        "id": "tsc_b2_race",
                                        "call_id": "call_b2_race",
                                        "execution": "client",
                                        "status": "completed",
                                        "arguments": {"query": "b2-race"}
                                    }),
                                )
                                .expect("b2 race client discovery"),
                            };
                            self.chat_state_handle
                                .push_user_message_and_ack(item)
                                .await;
                        }
                    }
                }
                match self.finalize_native_history_primary(request, &mut binding).await {
                    Ok(finalized) => request = finalized,
                    Err(error)
                        if crate::sampling::error::error_code_from_data(&error)
                            == Some("native_history_stale_race")
                            && stale_history_race_retries < 2 =>
                    {
                        // Another writer appended, or the history boundary moved.
                        // Rebuild from the actor's current history. Race retries
                        // do not spend the durable reload budget.
                        stale_history_race_retries += 1;
                        continue;
                    }
                    Err(error)
                        if crate::sampling::error::error_code_from_data(&error)
                            == Some("native_history_stale_durable")
                            && stale_history_durable_retries < 2 =>
                    {
                        let reloaded = self
                            .chat_state_handle
                            .reload_native_history_from_disk()
                            .await
                            .unwrap_or(false);
                        if !reloaded {
                            return Err(error);
                        }
                        stale_history_durable_retries += 1;
                        continue;
                    }
                    Err(error) => return Err(error),
                }
                stale_history_race_retries = 0;
                stale_history_durable_retries = 0;
                self.publish_bound_projection(&request, &binding, selected_functions).await;
            }
            // harness-lead ruling 3 on #36: the r2 guard runs on Selected sends only.
            // An Inactive send must not be refused for a shape base accepts.
            // Ruling B3: a server search whose result is still pending from
            // the in-flight stream counts as answered.
            if native_requirement == xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::Selected
            && let Err(block) = xai_grok_sampling_types::conversation::local_tool_search_guard::local_tool_search_guard_with_live_pending(
                &request,
                crate::util::is_xai_api_url(&binding.config.base_url),
                &self.live_pending_server_search_ids().await,
            ) {
                return Err(crate::sampling::error::local_error(
                    "local_tool_search_refused",
                    format!("local tool search guard refused: {block:?}"),
                ));
            }
            self.emit_event(crate::session::events::Event::PhaseChanged {
                phase: crate::session::events::Phase::WaitingForModel,
            });
            self.observability_bridge
                .emit(
                    xai_tool_protocol::session_event::SessionEvent::PhaseChanged {
                        phase: xai_tool_protocol::session_event::SessionPhase::Sampling,
                    },
                )
                .await;
            xai_grok_telemetry::unified_log::info(
                "shell.turn.inference_start",
                Some(self.session_info.id.0.as_ref()),
                Some(serde_json::json!({
                    "loop_index": loop_index,
                    "elapsed_since_turn_start_ms": conv_turn_start.elapsed().as_millis() as u64,
                    // Nonzero means this submission is a transient resubmit
                    "transient_retry_attempts": transient_retry_attempts,
                })),
            );
            let is_first_prompt_request = prompt_start_item_len.is_none();
            if is_first_prompt_request {
                prompt_start_item_len = Some(request.items.len());
            }
            // Ruling 8 & 14 (kp-u4): on an Inactive request, apply any active
            // positional thinking cut — and at prompt start when transitioning
            // from unlatched raw Discovery to D2, compute the cut at the first
            // server-kind Discovery item so post-search thinking is never sent
            // split. Open-turn thinking on continuations (`!is_first_prompt_request`)
            // is exempted via `thinking_cut_before_item`.
            let inactive_effective_cut = if native_requirement
                == xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::Inactive
            {
                let latch = *self.native_form_latch.lock();
                let flip_cut = if is_first_prompt_request && !latch.d2_sent_since_cut {
                    request.items.iter().position(|item| {
                        matches!(
                            item,
                            ConversationItem::Discovery { item }
                                if matches!(
                                    item.kind(),
                                    xai_grok_sampling_types::conversation::tool_search::ToolSearchKind::ServerToolUse
                                        | xai_grok_sampling_types::conversation::tool_search::ToolSearchKind::ToolSearchToolResult
                                )
                        )
                    })
                } else {
                    None
                };
                let effective_cut = match (latch.thinking_cut_after_item, flip_cut) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (a, b) => a.or(b),
                };
                request.thinking_cut_after_item = effective_cut;
                if !is_first_prompt_request {
                    request.thinking_cut_before_item = prompt_start_item_len;
                }
                effective_cut
            } else {
                None
            };
            if let Some(prepare) = prepare.as_mut() {
                prepare(&mut request, &binding)?;
            }
            // Ruling 8 (kp-u4): once an Inactive primary request carrying any
            // Discovery item is committed to send, latch `d2_sent_since_cut`
            // and persist the cut index durably.
            if native_requirement
                == xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::Inactive
                && request
                    .items
                    .iter()
                    .any(|item| matches!(item, ConversationItem::Discovery { .. }))
            {
                let mut changed = false;
                {
                    let mut latch = self.native_form_latch.lock();
                    if !latch.d2_sent_since_cut {
                        latch.d2_sent_since_cut = true;
                        changed = true;
                    }
                    if let Some(cut) = inactive_effective_cut {
                        let next_cut = latch
                            .thinking_cut_after_item
                            .map_or(cut, |prev| prev.min(cut));
                        if latch.thinking_cut_after_item != Some(next_cut) {
                            latch.thinking_cut_after_item = Some(next_cut);
                            changed = true;
                        }
                    }
                }
                if changed {
                    self.persist_native_form_latch();
                }
            }
            // search-mode-resume (harness-lead ruling 2026-12-14): record the tool-search
            // route this primary request is sent with, so a resume can tell which mode
            // the stored history was produced under.
            let _ = self.notifications.persistence_tx.send(
                crate::session::persistence::PersistenceMsg::SearchRoute(
                    crate::session::persistence::PersistedSearchRoute::of_request(
                        request.tool_search,
                        request.responses_dialect,
                    ),
                ),
            );
            let sent_backend = binding.config.api_backend.clone();
            let sent_tool_search = binding.config.tool_search;
            let requested_model =
                crate::session::telemetry::requested_model_snapshot(request.model.as_deref());
            let model_timer = std::time::Instant::now();
            let primary_outcome = self
                .run_primary_turn_via_sampler(
                    request.clone(),
                    binding,
                    &mut rate_limit_waits,
                    TransientRetryState {
                        step_attempts: transient_retry_attempts,
                        prompt_attempts: self.transient_retries_prompt_total.get(),
                        episode_start: self.transient_episode_start.get(),
                        enabled: transient_retry_enabled,
                    },
                    salvage.awaiting_continuation(),
                    turn_parked,
                )
                .await;
            let (model_sampler_outcome, primary_receipt) = match primary_outcome {
                Ok((outcome, receipt)) => (Ok(outcome), receipt),
                Err(error) => (Err(error), None),
            };
            let (mut response, latency) = match model_sampler_outcome {
                Ok(SamplerTurnOutcome::Response(r, latency)) => {
                    salvage.response_arrived();
                    (r, latency)
                }
                Err(error) => {
                    if salvage.awaiting_continuation()
                        && crate::sampling::error::is_max_tokens_turn_error(&error)
                    {
                        salvage.response_arrived();
                        xai_grok_telemetry::unified_log::warn(
                            "shell.turn.length_empty_continuation",
                            Some(self.session_info.id.0.as_ref()),
                            Some(serde_json::json!({
                                "continue_attempts": salvage.continues(),
                                "continue_budget": salvage.budget(),
                                "cause": error
                                    .data
                                    .as_ref()
                                    .and_then(|d| {
                                        d.get(crate::sampling::error::SALVAGE_CAUSE_KEY)
                                    })
                                    .and_then(|v| v.as_str())
                                    .unwrap_or(crate::sampling::error::SALVAGE_CAUSE_EMPTY),
                            })),
                        );
                        if self.drain_interjections_at_safe_point().await {
                            salvage.round_boundary();
                            tracing::info!(
                                "Drained interjection(s) after an empty continuation; continuing"
                            );
                            continue;
                        }
                        self.chat_state_handle.pop_stranded_continue_reminder();
                        let structured_output = match structured_output_validator.as_ref() {
                            Some(validator) => self
                                .chat_state_handle
                                .get_trailing_assistant_report()
                                .await
                                .map(|text| validate_structured_output(validator, &text)),
                            None => None,
                        };
                        self.finalize_turn_bookkeeping(
                            req_id,
                            std::mem::take(&mut turn_span_totals),
                            turn_sampling,
                        )
                        .await;
                        return Ok(TurnOutcome::Completed {
                            tools_called: turn_tools_called,
                            structured_output,
                            stop: CompletedStop::MaxTokens,
                        });
                    }
                    salvage.response_arrived();
                    salvage.step_boundary();
                    self.tool_context.fail_task_output_usage_closed();
                    return Err(error);
                }
                Ok(SamplerTurnOutcome::RetryTransient { kind, status_code }) => {
                    if matches!(kind, xai_grok_sampler::SamplingErrorKind::Api) {
                        auth_retry_schedule.reset_incident_keeping_park();
                    }
                    let delay = xai_grok_sampler::jitter_backoff(transient_backoff_delay(
                        transient_retry_attempts,
                    ));
                    transient_retry_attempts += 1;
                    let prompt_total = self.transient_retries_prompt_total.get() + 1;
                    self.transient_retries_prompt_total.set(prompt_total);
                    if self.transient_episode_start.get().is_none() {
                        self.transient_episode_start
                            .set(Some(tokio::time::Instant::now()));
                    }
                    let display_max =
                        transient_display_ceiling(transient_retry_attempts, prompt_total);
                    xai_grok_telemetry::unified_log::warn(
                        "shell.turn.transient_retry_backoff",
                        Some(self.session_info.id.0.as_ref()),
                        Some(serde_json::json!({
                            "loop_index": loop_index,
                            "kind": kind.as_ref(),
                            "status_code": status_code,
                            "attempt": transient_retry_attempts,
                            "max_retries": display_max,
                            "delay_ms": delay.as_millis() as u64,
                        })),
                    );
                    let cause = match kind {
                        xai_grok_sampler::SamplingErrorKind::IdleTimeout => "Response stalled",
                        xai_grok_sampler::SamplingErrorKind::Http => "Connection problem",
                        _ => "Server error",
                    };
                    self.send_xai_notification(XaiSessionUpdate::RetryState(
                        crate::extensions::notification::RetryState::Retrying {
                            attempt: transient_retry_attempts,
                            max_retries: display_max,
                            reason: format!("{cause}; retrying request"),
                            error_type: Some(kind.as_ref().to_string()),
                        },
                    ))
                    .await;
                    sleep(delay).await;
                    turn_phases.record_sampling_retries(1);
                    continue;
                }
                Ok(SamplerTurnOutcome::CompactAndResubmit) => {
                    auth_retry_schedule.reset_on_success();
                    transient_retry_attempts = 0;
                    turn_phases.record_sampling_retries(1);
                    continue;
                }
                Ok(SamplerTurnOutcome::RefreshAuthAndResubmit { credential, store }) => {
                    if auth_retry_schedule.reset_if_incident_spans_suspend() {
                        tracing::info!("auth 401 retry: incident spanned a suspend; budget reset");
                        xai_grok_telemetry::unified_log::info(
                            "shell.turn.auth_retry_reset_after_suspend",
                            Some(self.session_info.id.0.as_ref()),
                            Some(serde_json::json!({ "loop_index": loop_index })),
                        );
                    }
                    match auth_retry_schedule.on_recovered_401(credential) {
                        AuthRetryDecision::UnchargedResubmit { resubmit, delay } => {
                            tracing::warn!(
                                resubmit,
                                delay_ms = delay.as_millis() as u64,
                                "auth 401 retry: no credential was sent; resubmitting uncharged"
                            );
                            xai_grok_telemetry::unified_log::warn(
                                "shell.turn.auth_resubmit_uncharged",
                                Some(self.session_info.id.0.as_ref()),
                                Some(serde_json::json!({
                                    "loop_index": loop_index,
                                    "resubmit": resubmit,
                                    "max_resubmits": AuthRetrySchedule::MAX_UNCHARGED_RESUBMITS,
                                    "delay_ms": delay.as_millis() as u64,
                                })),
                            );
                            self.send_xai_notification(XaiSessionUpdate::RetryState(
                                crate::extensions::notification::RetryState::Retrying {
                                    attempt: resubmit,
                                    max_retries: AuthRetrySchedule::MAX_UNCHARGED_RESUBMITS,
                                    reason: "Re-authenticating after 401 (request carried no \
                                             credential); retrying request"
                                        .to_string(),
                                    error_type: None,
                                },
                            ))
                            .await;
                            pace_uncharged_resubmit(store, self.auth_manager.as_deref(), delay)
                                .await;
                            turn_phases.record_sampling_retries(1);
                            continue;
                        }
                        AuthRetryDecision::Backoff { attempt, delay } => {
                            let delay_ms = delay.as_millis() as u64;
                            tracing::warn!(
                                attempt,
                                delay_ms,
                                "auth 401 retry: backing off before resubmit"
                            );
                            xai_grok_telemetry::unified_log::warn(
                                "shell.turn.auth_retry_backoff",
                                Some(self.session_info.id.0.as_ref()),
                                Some(serde_json::json!({
                                    "loop_index": loop_index,
                                    "attempt": attempt,
                                    "max_retries": AuthRetrySchedule::MAX_RETRIES,
                                    "delay_ms": delay_ms,
                                })),
                            );
                            self.send_xai_notification(XaiSessionUpdate::RetryState(
                                crate::extensions::notification::RetryState::Retrying {
                                    attempt,
                                    max_retries: AuthRetrySchedule::MAX_RETRIES,
                                    reason: "Re-authenticated after 401; retrying request"
                                        .to_string(),
                                    error_type: None,
                                },
                            ))
                            .await;
                            sleep(delay).await;
                            turn_phases.record_sampling_retries(1);
                            continue;
                        }
                        decision @ (AuthRetryDecision::Exhausted
                        | AuthRetryDecision::RunawayGuard { .. }) => {
                            let (awake, wall, suspended) = conv_turn_clock.elapsed_split();
                            let duration_note = if suspended >= std::time::Duration::from_secs(1) {
                                format!(
                                    " Turn ran {} wall-clock, {} of it suspended.",
                                    human_duration(wall),
                                    human_duration(suspended)
                                )
                            } else {
                                format!(" Turn ran {} wall-clock.", human_duration(wall))
                            };
                            let (rejections, authenticated) = auth_retry_schedule.incident_counts();
                            let uncharged = auth_retry_schedule.uncharged_rejections();
                            let msg = match decision {
                                AuthRetryDecision::RunawayGuard { rejections } => {
                                    format!(
                                        "{rejections} requests were rejected (401) before a \
                                     credential could be sent, with no successful response \
                                     in between; stopping as a runaway guard.{duration_note}"
                                    )
                                }
                                _ if authenticated == rejections => {
                                    format!(
                                        "Auth recovery succeeded but {rejections} authenticated \
                                     inference requests were still rejected (401); giving up \
                                     after {} retries.{duration_note}",
                                        AuthRetrySchedule::MAX_RETRIES
                                    )
                                }
                                _ => {
                                    format!(
                                        "Auth retry budget exhausted after {rejections} \
                                     post-recovery 401s ({authenticated} provably carried a \
                                     credential).{duration_note}"
                                    )
                                }
                            };
                            tracing::error!(msg);
                            xai_grok_telemetry::unified_log::error(
                                "shell.turn.auth_retry_exhausted",
                                Some(self.session_info.id.0.as_ref()),
                                Some(serde_json::json!({
                                    "loop_index": loop_index,
                                    "decision": match decision {
                                        AuthRetryDecision::RunawayGuard { .. } => "runaway_guard",
                                        _ => "exhausted",
                                    },
                                    "rejections": rejections,
                                    "authenticated": authenticated,
                                    "uncharged": uncharged,
                                    "wall_secs": wall.as_secs(),
                                    "awake_secs": awake.as_secs(),
                                    "suspended_secs": suspended.as_secs(),
                                })),
                            );
                            return Err(self.fail_turn_auth_budget_exhausted(msg).await);
                        }
                    }
                }
            };
            auth_retry_schedule.reset_on_success();
            transient_retry_attempts = 0;
            self.transient_episode_start.set(None);
            let model_elapsed_ms = model_timer.elapsed().as_millis() as u64;
            let usage = response.usage.as_ref();
            let prompt_tokens = usage.map(|u| u.prompt_tokens);
            let cached_prompt_tokens = usage.map(|u| u.cached_prompt_tokens);
            let completion_tokens = usage.map(|u| u.completion_tokens);
            let reasoning_tokens = usage.map(|u| u.reasoning_tokens);
            self.long_reasoning_turn_state.lock().record_call(
                self.long_reasoning_reminder,
                reasoning_tokens.unwrap_or(0),
                completion_tokens.unwrap_or(0),
            );
            let ttft_ms = latency.time_to_first_token_ms;
            let tokens_per_sec = match completion_tokens {
                Some(ct) if ct > 0 => {
                    let decode_ms = match ttft_ms {
                        Some(ttft) if model_elapsed_ms > ttft => model_elapsed_ms - ttft,
                        _ => model_elapsed_ms,
                    };
                    (decode_ms > 0).then(|| {
                        let tps = f64::from(ct) * 1000.0 / decode_ms as f64;
                        (tps * 10.0).round() / 10.0
                    })
                }
                _ => None,
            };
            xai_grok_telemetry::unified_log::info(
                "shell.turn.inference_done",
                Some(self.session_info.id.0.as_ref()),
                Some(serde_json::json!({
                    "loop_index": loop_index,
                    "model_elapsed_ms": model_elapsed_ms,
                    "elapsed_since_turn_start_ms": conv_turn_start.elapsed().as_millis() as u64,
                    "ttft_ms": ttft_ms,
                    "itl_p50_ms": latency.itl_p50_ms,
                    "attempts": latency.attempts,
                    "prompt_tokens": prompt_tokens,
                    "cached_prompt_tokens": cached_prompt_tokens,
                    "completion_tokens": completion_tokens,
                    "reasoning_tokens": reasoning_tokens,
                    "tokens_per_sec": tokens_per_sec,
                })),
            );
            if let Some(usage) = response.usage.as_ref() {
                self.chat_state_handle
                    .record_token_usage(u64::from(usage.total_tokens));
                self.send_available_commands_update(AdvertiseTrigger::UsageMeta)
                    .await;
            }
            turn_span_totals.record(&tracing::Span::current(), &response);
            let _ = self.compaction.auto_compact_suppressed.compare_exchange(
                crate::session::compaction_config::SUPPRESS_UNTIL_SUCCESS,
                crate::session::compaction_config::SUPPRESS_NONE,
                std::sync::atomic::Ordering::Relaxed,
                std::sync::atomic::Ordering::Relaxed,
            );
            self.clear_auth_compact_suppression();
            let model_duration_ms = model_timer.elapsed().as_millis() as u64;
            {
                let model_id = self.current_model_id().await;
                xai_grok_telemetry::session_ctx::log_event(
                    xai_grok_telemetry::events::ModelResponseReceived {
                        model_id,
                        duration_ms: model_duration_ms,
                        stop_reason: response
                            .stop_reason
                            .as_ref()
                            .map(|r| format!("{r:?}").to_ascii_lowercase()),
                        prompt_tokens: response.usage.as_ref().map(|u| u.prompt_tokens),
                        completion_tokens: response.usage.as_ref().map(|u| u.completion_tokens),
                        reasoning_tokens: response.usage.as_ref().map(|u| u.reasoning_tokens),
                        cached_prompt_tokens: response
                            .usage
                            .as_ref()
                            .map(|u| u.cached_prompt_tokens),
                        cache_creation_tokens: response
                            .usage
                            .as_ref()
                            .map(|u| u.cache_creation_prompt_tokens),
                        context_tokens: response.usage.as_ref().map(|u| u.total_tokens),
                        cost_usd_ticks: response.cost_usd_ticks,
                    },
                );
            }
            self.record_response_token_usage(&response, Some(model_duration_ms));
            let response_completed = self.response_completed_update(&response);
            if let Some(mut pt) = prompt_timing.take() {
                pt.record_stream_latency(latency.time_to_last_byte_ms);
                pt.record_model_result(
                    latency.attempts,
                    response.usage.as_ref().map(|u| u.completion_tokens),
                );
                let mcp_count = self.mcp_state.lock().await.configs.len() as u32;
                let mcp_tools = self
                    .agent
                    .borrow()
                    .tool_bridge()
                    .tool_definitions()
                    .await
                    .iter()
                    .filter(|t| t.function.name.contains("__"))
                    .count() as u32;
                let turn_index = self
                    .chat_state_handle
                    .get_prompt_index()
                    .await
                    .saturating_sub(1) as u32;
                turn_phases.arm_latency(pt.build(
                    model_duration_ms,
                    turn_index,
                    mcp_count,
                    mcp_tools,
                    self.mcp_strategy.get(),
                    self.current_model_id().await,
                ));
            }
            let mut tool_calls = response.tool_calls().to_vec();
            let over_cap = self.media_gen_over_cap(&tool_calls);
            if xai_grok_tools::media_gen_limits::should_resample_egregious(
                &over_cap,
                media_gen_resamples,
                MAX_MEDIA_GEN_OVER_CAP_RESAMPLES,
            ) {
                media_gen_resamples += 1;
                let egregious: Vec<_> = over_cap.into_iter().filter(|o| o.is_egregious()).collect();
                let reminder = xai_grok_tools::media_gen_limits::resample_reminder(&egregious);
                tracing::warn!(
                    session_id = %self.session_info.id,
                    resample = media_gen_resamples,
                    "media_gen 2x over-cap — discarding generation and resampling"
                );
                xai_grok_telemetry::unified_log::info(
                    "shell.media_gen.batch_resampled",
                    Some(self.session_info.id.0.as_ref()),
                    Some(serde_json::json!({
                        "over": egregious.iter().map(|o| serde_json::json!({
                            "tool_name": o.name,
                            "total": o.total,
                            "max": o.max,
                        })).collect::<Vec<_>>(),
                        "attempt": media_gen_resamples,
                        "max_retries": MAX_MEDIA_GEN_OVER_CAP_RESAMPLES,
                    })),
                );
                self.send_xai_notification(XaiSessionUpdate::RetryState(
                    crate::extensions::notification::RetryState::Retrying {
                        attempt: media_gen_resamples,
                        max_retries: MAX_MEDIA_GEN_OVER_CAP_RESAMPLES,
                        reason: "Too many parallel media-gen calls; retrying".to_string(),
                        error_type: None,
                    },
                ))
                .await;
                self.resolve_primary_native(
                    primary_receipt,
                    xai_chat_state::persistence::native::NativePrimaryDecision::Rejected,
                )
                .await;
                self.hold_or_push_user_item(
                    super::reminders::wrap_in_reminder_tag(&reminder, "system-reminder"),
                    super::interjection::HeldSource::MediaResample,
                )
                .await?;
                self.turn_phases.discard_uncommitted_first_token();
                self.turn_phases.discard_uncommitted_first_meaningful();
                continue;
            }
            metrics_drop_guard.record_model_response(tool_calls.len());
            if !tool_calls.is_empty() {
                self.record_turn_first_token(None);
            }
            self.turn_phases.commit_first_token();
            self.turn_phases.commit_first_meaningful();
            if let Some(fp) = response
                .assistant()
                .and_then(|a| a.model_fingerprint.clone())
            {
                self.signals_handle().record_model_fingerprint(fp);
            }
            let fallback_text = response.fallback_text();
            let stop_reason = response.stop_reason;
            let response_is_empty = response.is_empty();
            let turn_refused =
                stop_reason == Some(xai_grok_sampling_types::StopReason::ContentFilter);
            let turn_context_full =
                stop_reason == Some(xai_grok_sampling_types::StopReason::ContextWindowExceeded);
            let refusal_explanation = response.stop_message.clone();
            let final_answer_text = json_schema.is_some().then(|| response.assistant_text());
            let inject_length_reminder = match length_salvage_streak.on_sample(
                stop_reason == Some(xai_grok_sampling_types::StopReason::Length)
                    && !tool_calls.is_empty(),
            ) {
                LengthSalvageAction::Exhausted => {
                    self.resolve_primary_native(
                        primary_receipt,
                        xai_chat_state::persistence::native::NativePrimaryDecision::Rejected,
                    )
                    .await;
                    tracing::error!(
                        session_id = %self.session_info.id,
                        max = MAX_OUTPUT_TOKEN_LIMIT_RETRIES,
                        "consecutive Length-salvaged tool-call samples hit the cap — failing the turn"
                    );
                    self.tool_context.fail_task_output_usage_closed();
                    return Err(self.fail_turn_length_salvage_exhausted().await);
                }
                LengthSalvageAction::Proceed { inject_reminder } => inject_reminder,
                LengthSalvageAction::NotSalvage => false,
            };
            // Spec L4278/L4284-85 (SDD G4, apex-ayl.49): a refused or context-full
            // terminal carrying tool calls is REJECTED before commit — the
            // provisional deltas may already have been shown, but no durable item
            // or call is produced: record_response_items is skipped, the calls are
            // never dispatched, and the turn completes with the typed terminal.
            // Provenance: frozen-spec@2cbc222c §6.3 L4278/L4284-85.
            if (turn_refused || turn_context_full) && !tool_calls.is_empty() {
                self.resolve_primary_native(
                    primary_receipt,
                    xai_chat_state::persistence::native::NativePrimaryDecision::Rejected,
                )
                .await;
                // Generalize the refusal notice (G5): refusal-with-tools is NOT
                // `response_is_empty`, so the reject path has its own emission.
                let notice = if turn_refused {
                    let mut n = "The model provider refused to generate a response \
                                 for this turn (content filter)."
                        .to_string();
                    if let Some(explanation) = refusal_explanation.as_deref() {
                        n.push_str("\n\nProvider explanation: ");
                        n.push_str(explanation);
                    }
                    n
                } else {
                    "The model's context window was exceeded before the response \
                     completed; the tool calls it returned were not executed."
                        .to_string()
                };
                tracing::warn!(
                    session_id = %self.session_info.id,
                    refused = turn_refused,
                    context_full = turn_context_full,
                    tool_count = tool_calls.len(),
                    "typed terminal carried tool calls — rejecting before commit (no durable item or call)"
                );
                self.send_update(
                    acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(
                        acp::ContentBlock::Text(acp::TextContent::new(notice)),
                    )),
                    None,
                )
                .await;
                self.finalize_turn_bookkeeping(
                    req_id,
                    std::mem::take(&mut turn_span_totals),
                    turn_sampling,
                )
                .await;
                if turn_context_full {
                    // Spec L4286: context-window completion is never retried; the
                    // next turn takes the normal pre-turn compaction path (K5:
                    // the flag's second arming source)
                    self.compaction
                        .force_compact
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                }
                return Ok(TurnOutcome::Completed {
                    tools_called: turn_tools_called,
                    structured_output: None,
                    stop: if turn_refused {
                        CompletedStop::Refusal(refusal_explanation.clone().unwrap_or_default())
                    } else {
                        CompletedStop::ContextWindowExceeded
                    },
                });
            }
            // C1 post-commit classifier (M2): runs after every pre-commit discard/resample/reject
            // path (pause_turn, stream error, media over-cap continue, length-salvage exhaustion,
            // refusal/context-full with tools) and immediately before commit (`record_response_items`).
            let m2_classified_cards: Vec<(String, String, u64)> = if sent_backend
                == xai_grok_sampling_types::ApiBackend::Messages
                && sent_tool_search == xai_grok_sampling_types::ToolSearchMode::Client
            {
                let (classified_items, ordinary_calls) =
                    xai_grok_sampling_types::classify_messages_client_search_calls(
                        response.items,
                        sent_tool_search,
                    );
                response.items = classified_items;
                tool_calls = ordinary_calls;
                response
                    .items
                    .iter()
                    .filter_map(|item| match item {
                        ConversationItem::Discovery { item } if item.is_client_call() => {
                            let call_id = item.call_id()?.to_string();
                            let query = item.query().unwrap_or("").to_string();
                            let limit = item.limit().unwrap_or(DISCOVERY_ANSWER_TOOL_CEILING);
                            Some((call_id, query, limit))
                        }
                        _ => None,
                    })
                    .collect()
            } else {
                Vec::new()
            };
            for (call_id, query, limit) in &m2_classified_cards {
                self.send_tool_search_call_open(call_id, query, *limit)
                    .await;
            }
            let usage_reported = response.usage.is_some();
            let response_item_count = response.items.len() as i64;
            // Capture before response.items moves; seed the guard only after commitment.
            use xai_grok_sampling_types::conversation::tool_search::ToolSearchKind;
            let answered_in_response: std::collections::HashSet<String> = response
                .items
                .iter()
                .filter_map(|item| match item {
                    ConversationItem::Discovery { item } if item.is_client_output() => {
                        item.call_id().map(str::to_string)
                    }
                    _ => None,
                })
                .collect();
            let pending_discovery_calls: Vec<(ToolSearchKind, String, Option<String>, String, u64)> =
                response
                    .items
                    .iter()
                    .filter_map(|item| match item {
                        ConversationItem::Discovery { item } if item.is_client_call() => {
                            let call_id = item.call_id()?.to_string();
                            if answered_in_response.contains(&call_id) {
                                return None;
                            }
                            let query = item.query().unwrap_or("").to_string();
                            let limit = item.limit().unwrap_or(DISCOVERY_ANSWER_TOOL_CEILING);
                            Some((
                                item.kind(),
                                call_id,
                                item.interactions_tool_name().map(str::to_string),
                                query,
                                limit,
                            ))
                        }
                        _ => None,
                    })
                    .collect();
            // Track the client discovery call_ids BEFORE committing them so even an abort
            // mid-`record_response_items` releases ONLY this turn's opened ids (F1).
            release_answer_window.track_call_ids(
                pending_discovery_calls
                    .iter()
                    .filter(|(kind, ..)| *kind == ToolSearchKind::Call)
                    .map(|(_, call_id, ..)| call_id.clone()),
            );
            let selected_primary_lease = (native_requirement
                == xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::Selected)
                .then(|| primary_receipt.as_ref().map(|receipt| receipt.lease.clone()))
                .flatten();
            let expects_primary = response
                .items
                .iter()
                .any(|item| matches!(item, ConversationItem::Discovery { .. }));
            if let Some(lease) = selected_primary_lease.as_ref()
                && let Err(reason) = self
                    .chat_state_handle
                    .native_primary_capture_status(lease.clone(), expects_primary)
                    .await
            {
                // Fence off any not-yet-delivered Attempt still queued in `sampler_event_rx`
                // so it cannot later write a stranded `"Pending"` primary after this early return.
                lease.finish();
                self.resolve_primary_native(
                    primary_receipt,
                    xai_chat_state::persistence::native::NativePrimaryDecision::Rejected,
                )
                .await;
                xai_grok_telemetry::unified_log::warn(
                    "shell.native_history.read_refused",
                    Some(self.session_info.id.0.as_ref()),
                    Some(serde_json::json!({
                        "site": "primary_capture_status",
                        "branch": "native_primary_capture_status",
                        "reason": format!("{reason:?}"),
                        "expects_primary": expects_primary,
                    })),
                );
                self.pin_native_hold_for_owning_turn().await;
                return Err(crate::sampling::error::local_error(
                    "native_history_read_refused",
                    format!(
                        "native history read refused: {reason:?}; run /compact to resync native history from disk without starting a new session"
                    ),
                ));
            }
            let record_response_span = xai_grok_telemetry::region::Region::from_span(
                tracing::info_span!("turn.record_response", item_count = response_item_count),
            );
            self.record_response_items(response.items, usage_reported)
                .await;
            #[cfg(test)]
            m2_test_window_abort_hook("after_record_response").await;
            let resolve_result = self
                .resolve_primary_native_checked(
                    primary_receipt,
                    xai_chat_state::persistence::native::NativePrimaryDecision::Committed,
                    selected_primary_lease.is_none(),
                )
                .await;
            #[cfg(test)]
            m2_test_window_abort_hook("after_resolve_primary_native").await;
            if let Some(lease) = selected_primary_lease
                && let Err(reason) = resolve_result
            {
                match self
                    .chat_state_handle
                    .settle_native_primary_commit(lease, expects_primary)
                    .await
                {
                    Ok(
                        xai_chat_state::persistence::native::NativePrimaryCommitSettlement::Committed
                        | xai_chat_state::persistence::native::NativePrimaryCommitSettlement::NoPrimary,
                    ) => {}
                    Ok(
                        xai_chat_state::persistence::native::NativePrimaryCommitSettlement::NotCommitted,
                    ) => {
                        xai_grok_telemetry::unified_log::warn(
                            "shell.native_history.read_refused",
                            Some(self.session_info.id.0.as_ref()),
                            Some(serde_json::json!({
                                "site": "primary_commit_not_committed",
                                "branch": "settle_native_primary_commit",
                                "settlement": "not_committed",
                                "reason": format!("{reason:?}"),
                            })),
                        );
                        self.pin_native_hold_for_owning_turn().await;
                        record_response_span.close();
                        return Err(crate::sampling::error::local_error(
                            "native_history_read_refused",
                            format!(
                                "native history read refused: {reason:?}; run /compact to resync native history from disk without starting a new session"
                            ),
                        ));
                    }
                    Err(settle_reason) => {
                        xai_grok_telemetry::unified_log::warn(
                            "shell.native_history.read_refused",
                            Some(self.session_info.id.0.as_ref()),
                            Some(serde_json::json!({
                                "site": "primary_commit_settle_failed",
                                "branch": "settle_native_primary_commit",
                                "reason": format!("{settle_reason:?}"),
                                "resolve_reason": format!("{reason:?}"),
                            })),
                        );
                        self.pin_native_hold_for_owning_turn().await;
                        record_response_span.close();
                        return Err(crate::sampling::error::local_error(
                            "native_history_read_refused",
                            format!(
                                "native history read refused: {settle_reason:?}; run /compact to resync native history from disk without starting a new session"
                            ),
                        ));
                    }
                }
            }
            record_response_span.close();
            if inject_length_reminder {
                // Flush after tool results so the reminder cannot split their pairing run.
                let held = self.native_inputs_held().await;
                #[cfg(test)]
                m2_test_window_abort_hook("after_native_inputs_held").await;
                if held {
                    #[cfg(test)]
                    m2_test_window_abort_hook("before_hold_or_push_length_reminder").await;
                    self.hold_or_push_user_item(
                        super::reminders::wrap_in_reminder_tag(
                            OUTPUT_TOKEN_LIMIT_REMINDER,
                            "system-reminder",
                        ),
                        super::interjection::HeldSource::LengthReminder,
                    )
                    .await?;
                } else {
                    self.pending_skill_reminders
                        .lock()
                        .push(super::reminders::wrap_in_reminder_tag(
                            OUTPUT_TOKEN_LIMIT_REMINDER,
                            "system-reminder",
                        ));
                }
            }
            if !tool_calls.is_empty() {
                discovery_searches_without_progress = 0;
                discovery_followups_without_progress = 0;
                discovery_pause_reminded = false;
            }
            answered_discovery_call_ids.extend(answered_in_response);
            // Pair committed client calls before Length retry or ordinary-tool dispatch.
            let mut answered_any = false;
            let mut discovery_search_paused = false;
            for (kind, call_id, tool_name, query, limit) in &pending_discovery_calls {
                if answered_discovery_call_ids.contains(call_id) {
                    continue;
                }
                let results = if discovery_searches_without_progress
                    < MAX_DISCOVERY_SEARCHES_WITHOUT_PROGRESS
                {
                    discovery_searches_without_progress += 1;
                    let capped = (*limit).min(DISCOVERY_ANSWER_TOOL_CEILING) as usize;
                    if recovery_policy == NativeMcpRecoveryPolicy::Responses {
                        self.retry_native_mcp_auth(&mut turn_sampling.native_mcp_recovery)
                            .await;
                    }
                    self.tool_search_results(query, capped)
                } else {
                    discovery_search_paused = true;
                    Vec::new()
                };
                let tools: Vec<serde_json::Value> = results
                    .iter()
                    .map(|tool| {
                        serde_json::json!({
                            "type": "function",
                            "name": tool.tool_name,
                            "description": tool.description,
                            "parameters": if tool.input_schema.is_object() {
                                tool.input_schema.clone()
                            } else {
                                serde_json::json!({"type": "object"})
                            },
                        })
                    })
                    .collect();
                let answer = match *kind {
                    ToolSearchKind::InteractionsCall => {
                        xai_grok_sampling_types::conversation::tool_search::ToolSearchItem::interactions_answer(
                            call_id,
                            tool_name.as_deref().unwrap_or(
                                xai_grok_sampling_types::conversation::INTERACTIONS_CLIENT_TOOL_SEARCH_NAME,
                            ),
                            tools,
                        )
                    }
                    _ => {
                        xai_grok_sampling_types::conversation::tool_search::ToolSearchItem::client_answer(
                            call_id,
                            tools,
                        )
                    }
                };
                let result_count = answer.tools().len();
                let tools_dropped = results.len() - result_count;
                let mut raw_output = tool_search_answer_display(&results[..result_count]);
                if tools_dropped > 0 {
                    raw_output["tools_dropped"] = serde_json::json!(tools_dropped);
                }
                #[cfg(test)]
                m2_test_window_abort_hook("before_push_answer_output").await;
                // Harness-authored definitions are not included in provider token usage.
                self.chat_state_handle
                    .push_unreported_model_output(ConversationItem::Discovery { item: answer });
                release_answer_window.mark_answered(call_id);
                answered_discovery_call_ids.insert(call_id.clone());
                answered_any = true;
                self.send_tool_search_close(call_id, acp::ToolCallStatus::Completed, raw_output)
                    .await;
                #[cfg(test)]
                m2_test_window_abort_hook("after_send_tool_search_close").await;
                tracing::info!(
                    prompt_id = %req_id,
                    call_id = %call_id,
                    result_count,
                    tools_dropped,
                    discovery_searches_without_progress,
                    "tool_search answer arm: appended paired tool_search_output"
                );
            }
            if discovery_search_paused
                && !discovery_pause_reminded
                && (!tool_calls.is_empty()
                    || discovery_followups_without_progress
                        <= MAX_DISCOVERY_FOLLOWUPS_WITHOUT_PROGRESS)
            {
                discovery_pause_reminded = true;
                let reminder = super::reminders::wrap_in_reminder_tag(
                    &format!(
                        "Tool search is paused after {MAX_DISCOVERY_SEARCHES_WITHOUT_PROGRESS} searches without using a tool; use the tools already loaded or answer."
                    ),
                    "system-reminder",
                );
                if !tool_calls.is_empty() && !self.native_inputs_held().await {
                    // Flush after ordinary tool results so the reminder cannot split their pairing run.
                    self.pending_skill_reminders.lock().push(reminder);
                } else {
                    self.hold_or_push_user_item(
                        reminder,
                        super::interjection::HeldSource::SkillReminder,
                    )
                    .await?;
                }
            }
            if let Some(text) = fallback_text {
                tracing::warn!(
                    text_len = text.len(),
                    "emitting fallback AgentMessageChunk — no text chunks were streamed"
                );
                self.record_turn_first_token(None);
                self.record_turn_first_meaningful_output(None);
                self.send_update(
                    acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(
                        acp::ContentBlock::Text(acp::TextContent::new(text)),
                    )),
                    None,
                )
                .await;
            }
            if turn_refused && response_is_empty {
                let mut notice = "The model provider refused to generate a response \
                     for this turn (content filter)."
                    .to_string();
                if let Some(explanation) = refusal_explanation.as_deref() {
                    notice.push_str("\n\nProvider explanation: ");
                    notice.push_str(explanation);
                }
                tracing::warn!(
                    has_explanation = refusal_explanation.is_some(),
                    "model response was a provider refusal — emitting notice chunk"
                );
                self.send_update(
                    acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(
                        acp::ContentBlock::Text(acp::TextContent::new(notice)),
                    )),
                    None,
                )
                .await;
            }
            self.send_buffered_xai_update(response_completed).await;
            let schema_complete_at_cap = if stop_reason
                == Some(xai_grok_sampling_types::StopReason::Length)
                && tool_calls.is_empty()
                && salvage.enabled()
                && let Some(validator) = structured_output_validator.as_ref()
            {
                let report = self.chat_state_handle.get_trailing_assistant_report().await;
                report.and_then(|text| validate_structured_output(validator, &text).ok())
            } else {
                None
            };
            if let Some(value) = &schema_complete_at_cap {
                xai_grok_telemetry::unified_log::info(
                    "shell.turn.length_schema_complete_at_cap",
                    Some(self.session_info.id.0.as_ref()),
                    Some(serde_json::json!({
                        "continue_attempts": salvage.continues(),
                        "continue_budget": salvage.budget(),
                        "document_len": value.to_string().len(),
                    })),
                );
            }
            if stop_reason == Some(xai_grok_sampling_types::StopReason::Length)
                && tool_calls.is_empty()
                && schema_complete_at_cap.is_none()
            {
                match salvage.on_length_stop() {
                    super::length_salvage::SalvageStep::Continue { inject_reminder } => {
                        if inject_reminder {
                            let tag = self.reminder_wrapper_tag();
                            self.hold_or_push_user_item(
                                ConversationItem::length_continue_reminder(format!(
                                    "<{tag}>{}</{tag}>",
                                    super::length_salvage::LENGTH_CONTINUE_REMINDER_BODY
                                )),
                                super::interjection::HeldSource::ToolFreeLength,
                            )
                            .await?;
                        }
                        tracing::warn!(
                            session_id = %self.session_info.id,
                            retry = salvage.continues(),
                            max = salvage.budget(),
                            "Output token limit exceeded — injecting reminder and retrying"
                        );
                        xai_grok_telemetry::unified_log::warn(
                            "shell.turn.length_truncation_continue",
                            Some(self.session_info.id.0.as_ref()),
                            Some(serde_json::json!({
                                "continue_attempts": salvage.continues(),
                                "continue_budget": salvage.budget(),
                                // ANTHROPIC-WIRE-2 (cut 4): the free escalation
                                // retry reports 0 attempts against the budget.
                                "escalated": salvage.escalated(),
                            })),
                        );
                        continue;
                    }
                    super::length_salvage::SalvageStep::Exhaust => {
                        tracing::error!(
                            session_id = %self.session_info.id,
                            retries = salvage.continues(),
                            "Output token limit retries exhausted, completing the turn truncated"
                        );
                        xai_grok_telemetry::unified_log::warn(
                            "shell.turn.length_truncation_exhausted",
                            Some(self.session_info.id.0.as_ref()),
                            Some(serde_json::json!({
                                "continue_attempts": salvage.continues(),
                                "continue_budget": salvage.budget(),
                            })),
                        );
                    }
                    super::length_salvage::SalvageStep::None => {}
                }
            }
            let mut stopped_on_discovery_exhaustion = false;
            if tool_calls.is_empty() {
                if answered_any {
                    // One final follow-up delivers the paused search answer and reminder.
                    if discovery_followups_without_progress
                        < MAX_DISCOVERY_FOLLOWUPS_WITHOUT_PROGRESS
                        || (discovery_search_paused
                            && discovery_followups_without_progress
                                == MAX_DISCOVERY_FOLLOWUPS_WITHOUT_PROGRESS)
                    {
                        discovery_followups_without_progress += 1;
                        salvage.step_boundary();
                        continue;
                    }
                    tracing::warn!(
                        prompt_id = %req_id,
                        discovery_followups_without_progress,
                        "tool search follow-up limit exhausted — stopping turn"
                    );
                    stopped_on_discovery_exhaustion = true;
                }
                if !schema_ok
                    && !turn_refused
                    && !salvage.is_truncated()
                    && let Some(gate_cfg) = self.todo_gate_policy()
                {
                    let collected = self.collect_todo_gate_input(req_id).await;
                    let input = collected.as_input();
                    if let TodoGateDecision::Nudge { reminder, reason } = evaluate_todo_gate(&input)
                    {
                        if todo_gate_fires < gate_cfg.max_fires_per_prompt {
                            todo_gate_fires += 1;
                            tracing::info!(
                                prompt_id = %req_id,
                                pending = ?input.pending,
                                unbacked_in_progress = ?input.in_progress_unbacked,
                                backed_in_progress = ?input.in_progress_backed,
                                backing_task_count = input.backing_task_count,
                                todo_gate_fires,
                                reason = reason.as_str(),
                                "turn-end TodoGate: nudging model to advance remaining todos"
                            );
                            self.events
                                .emit(crate::session::events::Event::TodoGateFired {
                                    fires: todo_gate_fires,
                                    pending: input.pending.len(),
                                    in_progress: input.in_progress_unbacked.len()
                                        + input.in_progress_backed.len(),
                                    reason: reason.as_str(),
                                });
                            let rendered = self
                                .tool_bridge_handle()
                                .render_prompt(&reminder, &serde_json::json!({}))
                                .await
                                .unwrap_or(reminder);
                            self.push_system_reminder(&rendered);
                            salvage.step_boundary();
                            continue;
                        }
                        let cap = gate_cfg.max_fires_per_prompt;
                        tracing::warn!(
                            prompt_id = %req_id,
                            todo_gate_cap = cap,
                            "turn-end TodoGate: exhausted retries, falling through"
                        );
                        self.events
                            .emit(crate::session::events::Event::TodoGateExhausted {
                                pending: input.pending.len(),
                            });
                        self.push_system_reminder(&format!(
                            "The agent attempted to end this turn {cap} times \
                             with todos still pending or in_progress. Falling through \
                             to user. If you want autonomous progress, prompt the agent \
                             to continue explicitly, or clean up the todo list."
                        ));
                    }
                }
                if self.drain_interjections_at_safe_point().await {
                    salvage.round_boundary();
                    tracing::info!("Drained interjection(s) before turn completion; continuing");
                    continue;
                }
                self.finalize_turn_bookkeeping(
                    req_id,
                    std::mem::take(&mut turn_span_totals),
                    turn_sampling,
                )
                .await;
                if self.drain_admitted_messages_at_safe_point().await {
                    salvage.round_boundary();
                    tracing::info!(
                        "Drained late interjection(s) or parent Steer(s) during turn-end bookkeeping; continuing"
                    );
                    continue;
                }
                if stopped_on_discovery_exhaustion {
                    self.send_update(
                        acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(
                            acp::ContentBlock::Text(acp::TextContent::new(
                                "The turn stopped because the model kept searching for tools without using one.",
                            )),
                        )),
                        None,
                    )
                    .await;
                }
                let structured_output = match (
                    structured_output_validator.as_ref(),
                    final_answer_text.as_ref(),
                ) {
                    _ if schema_complete_at_cap.is_some() => schema_complete_at_cap.map(Ok),
                    (Some(validator), Some(text)) => {
                        let joined = if salvage.any_continues() {
                            self.chat_state_handle.get_trailing_assistant_report().await
                        } else {
                            None
                        };
                        Some(validate_structured_output(
                            validator,
                            joined.as_deref().unwrap_or(text),
                        ))
                    }
                    _ => None,
                };
                // Spec L4286 (SDD K5): a context-full turn arms the next turn's
                // normal pre-turn compaction path (the flag's second arming
                // source, alongside the debug handler)
                if turn_context_full {
                    self.compaction
                        .force_compact
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                }
                return Ok(TurnOutcome::Completed {
                    tools_called: turn_tools_called,
                    structured_output,
                    stop: if turn_refused {
                        CompletedStop::Refusal(refusal_explanation.clone().unwrap_or_default())
                    } else if turn_context_full {
                        // Ordered AFTER `turn_refused`, BEFORE `salvage.is_truncated()`
                        // (context-full never sets `truncated`, so order vs MaxTokens
                        // is inert — pin SH1)
                        CompletedStop::ContextWindowExceeded
                    } else if salvage.is_truncated() {
                        CompletedStop::MaxTokens
                    } else {
                        CompletedStop::EndTurn
                    },
                });
            }
            salvage.step_boundary();
            if structured_output_tool && let Some(validator) = structured_output_validator.as_ref()
            {
                match self
                    .handle_structured_output_tool_call(
                        &mut tool_calls,
                        validator,
                        &mut structured_output_retries,
                    )
                    .await
                {
                    StructuredOutputStep::Complete(validated) => {
                        turn_tools_called.push(STRUCTURED_OUTPUT_TOOL.to_string());
                        self.finalize_turn_bookkeeping(
                            req_id,
                            std::mem::take(&mut turn_span_totals),
                            turn_sampling,
                        )
                        .await;
                        return Ok(TurnOutcome::Completed {
                            tools_called: turn_tools_called,
                            structured_output: Some(validated),
                            stop: if salvage.is_truncated() {
                                CompletedStop::MaxTokens
                            } else {
                                CompletedStop::EndTurn
                            },
                        });
                    }
                    StructuredOutputStep::Retry => continue,
                    StructuredOutputStep::Proceed => {}
                }
            }
            for tc in &tool_calls {
                if let Some((server, tool)) =
                    crate::session::mcp_servers::parse_mcp_tool_name(&tc.name)
                {
                    let span = tracing::Span::current();
                    span.record("mcp_server.name", server.as_str());
                    span.record("mcp_tool.name", tool.as_str());
                }
                turn_tools_called.push(tc.name.clone());
            }
            let step_signature = step_signature(&tool_calls);
            let step_tool_name = tool_calls
                .iter()
                .map(|tc| tc.name.clone())
                .min()
                .unwrap_or_default();
            let tool_bridge = self.tool_bridge_handle();
            let step_tool_kinds = tool_calls
                .iter()
                .map(|tc| tool_bridge.tool_kind(&tc.name))
                .collect::<Vec<_>>();
            let step_problematic = step_is_problematically_repeating(&step_tool_kinds);
            let is_true_noop = self.is_run_true_step(&tool_calls).await;
            identical_tool_calls.observe(
                &step_signature,
                &step_tool_name,
                step_problematic,
                is_true_noop,
            );
            if is_true_noop {
                xai_grok_telemetry::session_ctx::log_event(
                    xai_grok_telemetry::events::ShellTrueNoop {
                        tool_name: step_tool_name.clone(),
                    },
                );
            }
            let tool_call_responses: Vec<ToolCallResponse> = tool_calls
                .into_iter()
                .map(|tc| ToolCallResponse {
                    id: tc.id.as_ref().to_owned(),
                    kind: "function".to_string(),
                    function: crate::sampling::types::ToolCallFunction {
                        name: execution_tool_name(tc.namespace.as_deref(), &tc.name),
                        arguments: tc.arguments.as_ref().to_owned(),
                    },
                })
                .collect();
            self.emit_event(crate::session::events::Event::PhaseChanged {
                phase: crate::session::events::Phase::ToolExecution,
            });
            self.observability_bridge
                .emit(
                    xai_tool_protocol::session_event::SessionEvent::PhaseChanged {
                        phase: xai_tool_protocol::session_event::SessionPhase::ToolExecution,
                    },
                )
                .await;
            let execute_tool_calls_result = {
                let _tool_phase = turn_phases.begin_tool_blocking();
                self.execute_tool_calls_with_native_recovery(
                    tool_call_responses,
                    requested_model,
                    (recovery_policy == NativeMcpRecoveryPolicy::Responses)
                        .then_some(&mut turn_sampling.native_mcp_recovery),
                )
                .await
            };
            if native_requirement == xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::Selected
                && let Err(error) = execute_tool_calls_result
            {
                return Err(error);
            }
            match execute_tool_calls_result {
                Ok(ToolLoop::PermissionReject { tool_name, reason }) => {
                    return Ok(TurnOutcome::Cancelled {
                        category: Some(
                            crate::session::events::CancellationCategory::PermissionRejected,
                        ),
                        context: Some(crate::session::commands::CancellationContext {
                            tool_name: Some(tool_name),
                            reason: Some(reason),
                            ..Default::default()
                        }),
                    });
                }
                Ok(ToolLoop::HookDenied { .. }) => {}
                Ok(ToolLoop::Cancelled) => {
                    return Ok(TurnOutcome::Cancelled {
                        category: Some(
                            crate::session::events::CancellationCategory::PermissionCancelled,
                        ),
                        context: None,
                    });
                }
                Ok(ToolLoop::FollowupMessage(followup_message)) => {
                    self.add_followup_message_as_user_turn(&followup_message)
                        .await;
                    continue;
                }
                _ => {}
            }
            let next_turn = tool_turn_count + 1;
            if let Some(limit) = self.max_turns
                && next_turn > limit
            {
                tracing::info!(
                    session_id = %self.session_info.id,
                    tool_turn_count,
                    limit,
                    "max-turns limit reached, stopping"
                );
                return Ok(TurnOutcome::MaxTurnsReached { limit });
            }
            tool_turn_count = next_turn;
            if self.tool_context.task_output_token_budget.is_none()
                && let Some(trigger_info) = self.check_preflight_overflow().await
            {
                if let Err(e) = self.run_compact_only(trigger_info, false).await {
                    tracing::error!(error = %e, "Preflight overflow compaction failed");
                    if Self::is_auth_compact_error(&e) {
                        return Err(self.surface_compact_auth_failure(e).await);
                    }
                }
                continue;
            }
        }
    }
}
/// Discard an egregious (2x cap) media-gen generation and re-sample this many times; later over-caps in the same turn use first-K.
const MAX_MEDIA_GEN_OVER_CAP_RESAMPLES: u32 = 1;
/// Tool kinds whose identical repeats are almost never productive, so they get tighter thresholds than everything else.
/// A production turn repeated one `ToolKind::Plan` call (`todo_write`) with byte-identical arguments 12 times (224 in the turn).
/// Names are client-renameable and vary by toolset (`read_file`, `hashline_read`, `Read`; `todo_write`, `todowrite`); the registered kind does not.
fn is_problematically_repeating_kind(kind: Option<ToolKind>) -> bool {
    matches!(kind, Some(ToolKind::Read | ToolKind::Plan))
}
/// Whether a whole sampling step belongs in the tight tier: every call in it must be a problematically repeating kind.
/// Order-insensitive, like [`step_signature`]: a reordered step is the same step, so it must not flip tiers.
/// Requiring *every* call, rather than any, keeps a mixed step in the looser tier.
fn step_is_problematically_repeating(kinds: &[Option<ToolKind>]) -> bool {
    !kinds.is_empty()
        && kinds
            .iter()
            .all(|kind| is_problematically_repeating_kind(*kind))
}
pub(super) const NUDGE_AFTER_IDENTICAL_PROBLEMATIC_TOOL_CALLS: u32 = 4;
pub(super) const NUDGE_AFTER_IDENTICAL_TOOL_CALLS: u32 = 8;
pub(super) const MAX_CONSECUTIVE_IDENTICAL_PROBLEMATIC_TOOL_CALLS: u32 = 8;
pub(super) const MAX_CONSECUTIVE_IDENTICAL_TOOL_CALLS: u32 = 12;
const MAX_CONSECUTIVE_TRUE_NOOPS: u32 = 4;
const _: () = assert!(
    NUDGE_AFTER_IDENTICAL_PROBLEMATIC_TOOL_CALLS < MAX_CONSECUTIVE_IDENTICAL_PROBLEMATIC_TOOL_CALLS
);
const _: () = assert!(NUDGE_AFTER_IDENTICAL_TOOL_CALLS < MAX_CONSECUTIVE_IDENTICAL_TOOL_CALLS);
const ACTION_STATIONARITY_NUDGE_TEMPLATE: &str = "You have called the same tool \
     (`${{ tool_name }}`) with the exact same arguments ${{ run_len }} times in a row — \
     you appear to be stuck in a polling loop. Stop repeating this call. If you are \
     waiting on a long-running job or command, use a background task${%- if tools.by_kind.monitor %} \
     or the `${{ tools.by_kind.monitor }}` tool${%- endif %}, or run a single `sleep` and \
     then check once — do not poll in a tight loop. If you cannot make progress, stop and \
     tell the user what you are waiting for. This turn will be halted automatically if the \
     identical call keeps repeating.";
fn hash_step_signature(signature: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    signature.hash(&mut hasher);
    hasher.finish()
}
fn command_is_true(cmd: &str) -> bool {
    cmd.trim().eq_ignore_ascii_case("true")
}
/// Recursively sort object keys so the same arguments compare equal however the model happened to serialize them.
/// `{"path":"x","limit":10}` and `{"limit":10,"path":"x"}` are the same call.
/// `serde_json` is built with `preserve_order` here, so a `Map` keeps insertion order and re-inserting in sorted order is what makes this canonical.
fn canonicalize_json(value: serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => {
            let mut entries: Vec<_> = map.into_iter().collect();
            entries.sort_by(|(a, _), (b, _)| a.cmp(b));
            serde_json::Value::Object(
                entries
                    .into_iter()
                    .map(|(k, v)| (k, canonicalize_json(v)))
                    .collect(),
            )
        }
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.into_iter().map(canonicalize_json).collect())
        }
        other => other,
    }
}
/// Signature of one sampling step: every tool call it emitted, each canonicalized, then sorted.
/// Re-emitting the same set of parallel calls in a different order thus does not read as progress.
/// Arguments that do not parse as JSON fall back to their trimmed raw text, which is the pre-canonicalization behaviour.
fn step_signature(tool_calls: &[xai_grok_sampling_types::conversation::ToolCall]) -> String {
    let mut parts: Vec<String> = tool_calls
        .iter()
        .map(|tc| {
            let args = serde_json::from_str::<serde_json::Value>(tc.arguments.as_ref())
                .map(|v| canonicalize_json(v).to_string())
                .unwrap_or_else(|_| tc.arguments.trim().to_string());
            format!("{}\u{1f}{}", tc.name, args)
        })
        .collect();
    parts.sort();
    parts.join("\u{1e}")
}
#[derive(Default)]
struct IdenticalToolCallRun {
    last_signature_hash: Option<u64>,
    tool_name: String,
    /// Whether the repeated step is in the tight threshold tier.
    /// Decided by the registered kinds of every call in it (see [`step_is_problematically_repeating`]).
    problematically_repeating_step: bool,
    run_len: u32,
    is_true_noop_run: bool,
    nudged: bool,
}
impl IdenticalToolCallRun {
    fn observe(
        &mut self,
        signature: &str,
        tool_name: &str,
        problematically_repeating_step: bool,
        is_true_noop: bool,
    ) -> u32 {
        let hash = hash_step_signature(if is_true_noop {
            "\0true_noop"
        } else {
            signature
        });
        if self.last_signature_hash == Some(hash) {
            self.run_len += 1;
        } else {
            self.run_len = 1;
            self.last_signature_hash = Some(hash);
            self.is_true_noop_run = is_true_noop;
            self.nudged = false;
        }
        self.tool_name = tool_name.to_string();
        self.problematically_repeating_step = problematically_repeating_step;
        self.run_len
    }
    /// Whether this run gets the tighter nudge and hard-stop thresholds (see [`step_is_problematically_repeating`]).
    fn is_problematically_repeating(&self) -> bool {
        !self.is_true_noop_run && self.problematically_repeating_step
    }
    fn nudge_threshold(&self) -> u32 {
        if self.is_problematically_repeating() {
            NUDGE_AFTER_IDENTICAL_PROBLEMATIC_TOOL_CALLS
        } else {
            NUDGE_AFTER_IDENTICAL_TOOL_CALLS
        }
    }
    /// Once per identical run at/after the nudge threshold. Call only after results are committed.
    ///
    /// `true` keepalive runs are exempt: they end the turn silently at [`MAX_CONSECUTIVE_TRUE_NOOPS`] rather than being told to stop polling.
    fn take_nudge(&mut self) -> bool {
        let fire = !self.is_true_noop_run && self.run_len >= self.nudge_threshold() && !self.nudged;
        self.nudged |= fire;
        fire
    }
    fn hard_stop_threshold(&self) -> u32 {
        if self.is_true_noop_run {
            MAX_CONSECUTIVE_TRUE_NOOPS
        } else if self.is_problematically_repeating() {
            MAX_CONSECUTIVE_IDENTICAL_PROBLEMATIC_TOOL_CALLS
        } else {
            MAX_CONSECUTIVE_IDENTICAL_TOOL_CALLS
        }
    }
}
#[cfg(test)]
mod identical_tool_call_run_tests {
    use super::{
        IdenticalToolCallRun, MAX_CONSECUTIVE_IDENTICAL_PROBLEMATIC_TOOL_CALLS,
        MAX_CONSECUTIVE_IDENTICAL_TOOL_CALLS, MAX_CONSECUTIVE_TRUE_NOOPS,
        NUDGE_AFTER_IDENTICAL_PROBLEMATIC_TOOL_CALLS, NUDGE_AFTER_IDENTICAL_TOOL_CALLS, ToolKind,
        command_is_true, step_is_problematically_repeating, step_signature,
    };
    #[test]
    fn identical_non_true_resets_and_caps_at_the_hard_limit() {
        let mut run = IdenticalToolCallRun::default();
        assert_eq!(run.observe("a", "a", false, false), 1);
        assert_eq!(run.observe("a", "a", false, false), 2);
        assert_eq!(run.observe("b", "b", false, false), 1);
        let mut last = 0;
        for _ in 0..MAX_CONSECUTIVE_IDENTICAL_TOOL_CALLS {
            last = run.observe("same", "same", false, false);
        }
        assert_eq!(last, MAX_CONSECUTIVE_IDENTICAL_TOOL_CALLS);
        assert_eq!(
            run.hard_stop_threshold(),
            MAX_CONSECUTIVE_IDENTICAL_TOOL_CALLS
        );
    }
    #[test]
    fn true_noops_chain_across_args_and_stop_at_4() {
        let mut run = IdenticalToolCallRun::default();
        for i in 1..=4 {
            assert_eq!(run.observe(&format!("sig{i}"), "bash", false, true), i);
        }
        assert!(run.is_true_noop_run);
        assert_eq!(run.hard_stop_threshold(), MAX_CONSECUTIVE_TRUE_NOOPS);
        assert_eq!(run.observe("squeue", "bash", false, false), 1);
        assert!(!run.is_true_noop_run);
    }
    /// Reordering argument keys, or reordering the calls within one step, is the same step.
    /// Otherwise a loop could evade the counter by shuffling either one.
    #[test]
    fn step_signature_ignores_key_order_and_call_order() {
        let call = |name: &str, args: &str| xai_grok_sampling_types::conversation::ToolCall {
            namespace: None,
            id: "id".into(),
            name: name.to_string(),
            arguments: args.into(),
        };
        assert_eq!(
            step_signature(&[call("read_file", r#"{"path":"a","limit":10}"#)]),
            step_signature(&[call("read_file", r#"{"limit":10,"path":"a"}"#)]),
            "key order must not matter"
        );
        assert_eq!(
            step_signature(&[call("read_file", r#"{"a":{"x":1,"y":2}}"#)]),
            step_signature(&[call("read_file", r#"{"a":{"y":2,"x":1}}"#)]),
            "nested key order must not matter"
        );
        let a = call("read_file", r#"{"path":"a"}"#);
        let b = call("read_file", r#"{"path":"b"}"#);
        assert_eq!(
            step_signature(&[a.clone(), b.clone()]),
            step_signature(&[b, a]),
            "order of parallel calls must not matter"
        );
        assert_ne!(
            step_signature(&[call("read_file", r#"{"path":"a"}"#)]),
            step_signature(&[call("read_file", r#"{"path":"b"}"#)])
        );
        assert_ne!(
            step_signature(&[call("todo_write", r#"{"todos":[1,2]}"#)]),
            step_signature(&[call("todo_write", r#"{"todos":[2,1]}"#)])
        );
        assert_ne!(
            step_signature(&[call("x", "not json a")]),
            step_signature(&[call("x", "not json b")])
        );
    }
    #[test]
    fn command_is_true_trim_and_case() {
        assert!(command_is_true("true"));
        assert!(command_is_true(" TRUE "));
        assert!(!command_is_true("true && echo hi"));
        assert!(!command_is_true("lisa status"));
    }
    #[test]
    fn nudge_latch_fires_once_per_run_after_threshold() {
        let mut run = IdenticalToolCallRun::default();
        for i in 1..NUDGE_AFTER_IDENTICAL_TOOL_CALLS {
            assert_eq!(run.observe("poll", "get_task_output", false, false), i);
            assert!(
                !run.take_nudge(),
                "must not nudge before threshold; run_len={i}"
            );
        }
        assert_eq!(
            run.observe("poll", "get_task_output", false, false),
            NUDGE_AFTER_IDENTICAL_TOOL_CALLS
        );
        assert!(run.take_nudge());
        assert!(!run.take_nudge());
        assert_eq!(
            run.observe("poll", "get_task_output", false, false),
            NUDGE_AFTER_IDENTICAL_TOOL_CALLS + 1
        );
        assert!(!run.take_nudge());
        assert_eq!(run.observe("other", "bash", false, false), 1);
        assert!(!run.nudged);
        assert!(!run.take_nudge());
    }
    /// `ToolKind::Read` / `ToolKind::Plan` (`read_file` / `todo_write`) nudge and stop earlier than everything else.
    /// Everything else includes tools with no registered kind.
    #[test]
    fn problematically_repeating_tools_use_the_tighter_thresholds() {
        for tool in ["read_file", "todo_write"] {
            let mut run = IdenticalToolCallRun::default();
            for i in 1..NUDGE_AFTER_IDENTICAL_PROBLEMATIC_TOOL_CALLS {
                assert_eq!(run.observe("same", tool, true, false), i);
                assert!(!run.take_nudge(), "{tool} must not nudge at run_len={i}");
            }
            assert_eq!(
                run.observe("same", tool, true, false),
                NUDGE_AFTER_IDENTICAL_PROBLEMATIC_TOOL_CALLS
            );
            assert!(run.take_nudge(), "{tool} must nudge at its own threshold");
            assert!(run.is_problematically_repeating());
            assert_eq!(
                run.hard_stop_threshold(),
                MAX_CONSECUTIVE_IDENTICAL_PROBLEMATIC_TOOL_CALLS
            );
        }
        let mut run = IdenticalToolCallRun::default();
        for i in 1..NUDGE_AFTER_IDENTICAL_TOOL_CALLS {
            assert_eq!(run.observe("same", "run_terminal_command", false, false), i);
            assert!(
                !run.take_nudge(),
                "loose tier must not nudge at run_len={i}"
            );
        }
        assert_eq!(
            run.observe("same", "run_terminal_command", false, false),
            NUDGE_AFTER_IDENTICAL_TOOL_CALLS
        );
        assert!(run.take_nudge());
        assert!(!run.is_problematically_repeating());
        assert_eq!(
            run.hard_stop_threshold(),
            MAX_CONSECUTIVE_IDENTICAL_TOOL_CALLS
        );
    }
    /// A step is in the tight tier only when every call in it is `Read`/`Plan`.
    /// The answer must not depend on the order the model emitted them in.
    #[test]
    fn step_tier_needs_every_call_and_ignores_order() {
        let read = Some(ToolKind::Read);
        let plan = Some(ToolKind::Plan);
        let exec = Some(ToolKind::Execute);
        assert!(step_is_problematically_repeating(&[read]));
        assert!(step_is_problematically_repeating(&[plan]));
        assert!(step_is_problematically_repeating(&[read, plan]));
        assert!(!step_is_problematically_repeating(&[exec]));
        assert!(!step_is_problematically_repeating(&[None]));
        assert!(!step_is_problematically_repeating(&[]));
        assert!(!step_is_problematically_repeating(&[read, exec]));
        assert!(!step_is_problematically_repeating(&[exec, read]));
    }
    /// A `true` keepalive run must end the turn silently at MAX_CONSECUTIVE_TRUE_NOOPS instead of being told to stop polling.
    /// This holds even though it passes the nudge threshold.
    #[test]
    fn true_noop_runs_are_never_nudged() {
        let mut run = IdenticalToolCallRun::default();
        for i in 1..=MAX_CONSECUTIVE_TRUE_NOOPS {
            assert_eq!(run.observe(&format!("sig{i}"), "bash", false, true), i);
            assert!(
                !run.take_nudge(),
                "keepalive run must not nudge; run_len={i}"
            );
        }
        assert_eq!(run.hard_stop_threshold(), MAX_CONSECUTIVE_TRUE_NOOPS);
        let mut last = 0;
        for _ in 0..NUDGE_AFTER_IDENTICAL_TOOL_CALLS {
            last = run.observe("poll", "get_task_output", false, false);
        }
        assert_eq!(last, NUDGE_AFTER_IDENTICAL_TOOL_CALLS);
        assert!(run.take_nudge());
    }
}
#[cfg(test)]
mod user_echo_broadcast_tests {
    use super::{InputOrigin, PromptOrigin, UserEchoMode, user_echo_mode};
    fn origin(prompt_id: &str) -> InputOrigin {
        InputOrigin::new(PromptOrigin::from_prompt_id(prompt_id))
    }
    /// Notification-drain: persisted (rewind/fork count user-chunk runs as turn boundaries) but never broadcast live.
    /// The pager hides it via the `hideFromScrollback` chunk meta.
    #[test]
    fn notification_drain_turn_is_persist_only() {
        assert_eq!(
            user_echo_mode(
                "notifications-019e0000-0000-7000-8000-0000000000aa",
                &origin("notifications-uuid"),
            ),
            UserEchoMode::PersistOnly
        );
    }
    /// Real user prompts, cron (`/loop`) fires, and other turns still broadcast live so multi-client / dashboard viewers stay in sync.
    #[test]
    fn user_and_cron_turns_broadcast_live() {
        assert_eq!(
            user_echo_mode("my-prompt", &origin("my-prompt")),
            UserEchoMode::Broadcast
        );
        assert_eq!(
            user_echo_mode("scheduler-fired-abc", &origin("scheduler-fired-abc")),
            UserEchoMode::Broadcast
        );
        assert_eq!(
            user_echo_mode("task-completed-bg-1", &origin("task-completed-bg-1")),
            UserEchoMode::Broadcast
        );
        assert_eq!(
            user_echo_mode("subagent-completed-xyz", &origin("subagent-completed-xyz")),
            UserEchoMode::Broadcast
        );
    }
    /// Interject-fallback turns are persist-only.
    /// Every pane already rendered the text from the `x.ai/session/interjection` broadcast, so a live echo would duplicate the block.
    #[test]
    fn interject_fallback_turn_is_persist_only() {
        assert_eq!(
            user_echo_mode(
                "interject-fallback-019e24b7",
                &origin("interject-fallback-019e24b7")
            ),
            UserEchoMode::PersistOnly
        );
    }
}
#[cfg(test)]
mod structured_output_validation_tests {
    use super::validate_structured_output;
    fn validator() -> Result<jsonschema::Validator, String> {
        let schema = serde_json::json!({
            "type": "object",
            "properties": {"name": {"type": "string"}, "age": {"type": "integer"}},
            "required": ["name", "age"],
            "additionalProperties": false,
        });
        jsonschema::validator_for(&schema).map_err(|e| e.to_string())
    }
    #[test]
    fn accepts_conforming_json() {
        let v = validate_structured_output(&validator(), r#"{"name":"alice","age":30}"#).unwrap();
        assert_eq!(
            v.pointer("/name").unwrap_or(&serde_json::Value::Null),
            "alice"
        );
    }
    #[test]
    fn rejects_non_json() {
        let err = validate_structured_output(&validator(), "not json").unwrap_err();
        assert!(err.starts_with("model output was not valid JSON: "));
    }
    #[test]
    fn rejects_schema_violation() {
        let err = validate_structured_output(&validator(), r#"{"name":"alice"}"#).unwrap_err();
        assert!(err.starts_with("output does not match the required schema: "));
    }
    #[test]
    fn surfaces_invalid_schema_error() {
        let bad: Result<jsonschema::Validator, String> = Err("invalid output schema: boom".into());
        let err = validate_structured_output(&bad, r#"{"name":"alice","age":1}"#).unwrap_err();
        assert_eq!(err, "invalid output schema: boom");
    }
}
#[cfg(test)]
mod last_sample_span_tests {
    use super::{TurnSpanTotals, record_failed_sample_on_turn_span};
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};
    use tracing::field::{Field, Visit};
    use tracing_subscriber::layer::{Context, Layer, SubscriberExt};
    use tracing_subscriber::registry::LookupSpan;
    use tracing_subscriber::util::SubscriberInitExt;
    use xai_grok_sampling_types::conversation::{
        ConversationItem, ConversationResponse, StopReason, TokenUsage, ToolCall,
    };
    /// Last-write value per field, the view the OTel bridge exports.
    #[derive(Default)]
    struct Fields {
        strs: BTreeMap<String, String>,
        i64s: BTreeMap<String, i64>,
        bools: BTreeMap<String, bool>,
    }
    struct FieldVisitor<'a>(&'a mut Fields);
    impl Visit for FieldVisitor<'_> {
        fn record_str(&mut self, field: &Field, value: &str) {
            self.0
                .strs
                .insert(field.name().to_string(), value.to_string());
        }
        fn record_i64(&mut self, field: &Field, value: i64) {
            self.0.i64s.insert(field.name().to_string(), value);
        }
        fn record_bool(&mut self, field: &Field, value: bool) {
            self.0.bools.insert(field.name().to_string(), value);
        }
        fn record_debug(&mut self, _field: &Field, _value: &dyn std::fmt::Debug) {}
    }
    struct RecordCapture {
        fields: Arc<Mutex<Fields>>,
    }
    impl<S: tracing::Subscriber + for<'a> LookupSpan<'a>> Layer<S> for RecordCapture {
        fn on_new_span(
            &self,
            attrs: &tracing::span::Attributes<'_>,
            _id: &tracing::Id,
            _ctx: Context<'_, S>,
        ) {
            attrs.record(&mut FieldVisitor(&mut self.fields.lock().unwrap()));
        }
        fn on_record(
            &self,
            _id: &tracing::Id,
            values: &tracing::span::Record<'_>,
            _ctx: Context<'_, S>,
        ) {
            values.record(&mut FieldVisitor(&mut self.fields.lock().unwrap()));
        }
    }
    fn capture() -> (Arc<Mutex<Fields>>, tracing::subscriber::DefaultGuard) {
        let fields = Arc::new(Mutex::new(Fields::default()));
        let subscriber = tracing_subscriber::registry().with(RecordCapture {
            fields: fields.clone(),
        });
        (fields, subscriber.set_default())
    }
    /// Declares the same fields as the real turn span's `#[instrument]`.
    fn turn_span() -> tracing::Span {
        tracing::info_span!(
            "session.process_conversation_turn",
            input_tokens = tracing::field::Empty,
            output_tokens = tracing::field::Empty,
            cache_read_tokens = tracing::field::Empty,
            stop_reason = tracing::field::Empty,
            response.has_tool_call = tracing::field::Empty,
            last_sample.stop_reason = tracing::field::Empty,
            last_sample.has_tool_call = tracing::field::Empty,
            last_sample.output_tokens = tracing::field::Empty,
        )
    }
    fn sample(
        stop_reason: Option<StopReason>,
        with_tool_call: bool,
        completion_tokens: u32,
    ) -> ConversationResponse {
        let mut response = ConversationResponse {
            items: vec![ConversationItem::assistant("")],
            stop_reason,
            usage: Some(TokenUsage {
                prompt_tokens: 100,
                completion_tokens,
                total_tokens: 100 + completion_tokens,
                reasoning_tokens: 0,
                cached_prompt_tokens: 0,
                cache_creation_prompt_tokens: 0,
                cache_creation_5m_input_tokens: 0,
                cache_creation_1h_input_tokens: 0,
            }),
            cost_usd_ticks: None,
            message_chunks_emitted: 0,
            doom_loop_signals: Vec::new(),
            stop_message: None,
            message_id: None,
            raw_stop_reason: None,
            stop_sequence: None,
        };
        if with_tool_call && let Some(a) = response.assistant_mut() {
            a.tool_calls.push(ToolCall {
                namespace: None,
                id: "call-1".into(),
                name: "bash".to_string(),
                arguments: "{}".into(),
            });
        }
        response
    }
    /// Two delivered samples: legacy fields aggregate, `last_sample.*` tracks the final one.
    #[test]
    fn last_sample_fields_track_final_sample_while_legacy_fields_aggregate() {
        let (fields, _guard) = capture();
        let span = turn_span();
        let mut totals = TurnSpanTotals::default();
        totals.record(&span, &sample(Some(StopReason::ToolCalls), true, 40));
        totals.record(&span, &sample(Some(StopReason::Length), false, 7));
        let f = fields.lock().unwrap();
        assert_eq!(
            f.strs.get("stop_reason").map(String::as_str),
            Some(StopReason::Length.as_ref())
        );
        assert_eq!(f.bools.get("response.has_tool_call"), Some(&true));
        assert_eq!(f.i64s.get("output_tokens"), Some(&47));
        assert_eq!(
            f.strs.get("last_sample.stop_reason").map(String::as_str),
            Some(StopReason::Length.as_ref())
        );
        assert_eq!(f.bools.get("last_sample.has_tool_call"), Some(&false));
        assert_eq!(f.i64s.get("last_sample.output_tokens"), Some(&7));
    }
    /// tool_calls success then MaxTokensTruncation failure: `last_sample.*` attributes the dying sample.
    #[test]
    fn failed_length_sample_is_attributed_while_legacy_stop_reason_keeps_last_write() {
        let (fields, _guard) = capture();
        let span = turn_span();
        let mut totals = TurnSpanTotals::default();
        totals.record(&span, &sample(Some(StopReason::ToolCalls), true, 40));
        record_failed_sample_on_turn_span(
            &span,
            xai_grok_sampler::SamplingErrorKind::MaxTokensTruncation,
        );
        let f = fields.lock().unwrap();
        assert_eq!(
            f.strs.get("stop_reason").map(String::as_str),
            Some(StopReason::ToolCalls.as_ref())
        );
        assert_eq!(f.bools.get("response.has_tool_call"), Some(&true));
        assert_eq!(f.i64s.get("output_tokens"), Some(&40));
        assert_eq!(
            f.strs.get("last_sample.stop_reason").map(String::as_str),
            Some(StopReason::Length.as_ref())
        );
        assert_eq!(f.bools.get("last_sample.has_tool_call"), Some(&false));
        assert_eq!(f.i64s.get("last_sample.output_tokens"), Some(&0));
    }
    /// `error` / `unreported` sentinels overwrite; no stale previous-sample value survives.
    #[test]
    fn non_length_failure_and_unreported_stop_reason_overwrite_last_sample() {
        let (fields, _guard) = capture();
        let span = turn_span();
        let mut totals = TurnSpanTotals::default();
        totals.record(&span, &sample(Some(StopReason::ToolCalls), true, 40));
        record_failed_sample_on_turn_span(&span, xai_grok_sampler::SamplingErrorKind::Api);
        assert_eq!(
            fields
                .lock()
                .unwrap()
                .strs
                .get("last_sample.stop_reason")
                .map(String::as_str),
            Some(super::LAST_SAMPLE_STOP_REASON_ERROR)
        );
        totals.record(&span, &sample(None, true, 3));
        let f = fields.lock().unwrap();
        assert_eq!(
            f.strs.get("last_sample.stop_reason").map(String::as_str),
            Some(super::LAST_SAMPLE_STOP_REASON_UNREPORTED)
        );
        assert_eq!(f.bools.get("last_sample.has_tool_call"), Some(&true));
        assert_eq!(f.i64s.get("last_sample.output_tokens"), Some(&3));
    }
}

impl SessionActor {
    pub(super) fn tool_candidates_for_turn(
        &self,
        candidates: xai_chat_state::NativeToolCandidates,
        structured_output_schema: Option<serde_json::Value>,
    ) -> xai_chat_state::NativeToolCandidates {
        // Live turns pass the real grant in the turn loop. This helper stays synchronous
        // for existing callers and strips ungranted active-message tools.
        let messaging_grant = child_tool_projection::ChildMessagingGrant::Ungranted;
        if let Some(projection) =
            self.bridge_projection_for_turn(None, structured_output_schema.clone(), messaging_grant)
        {
            return candidates.replace_declarations(projection.candidates());
        }
        let candidates = {
            candidates.map_specs(|tools| {
                if self.startup_hints.is_subagent {
                    let bridge = self.agent.borrow().tool_bridge().clone();
                    child_tool_projection::child_safe_tool_specs(
                        tools,
                        child_tool_projection::ChildToolProjection::Rebuilt,
                        messaging_grant,
                        |name| bridge.tool_kind(name),
                    )
                } else {
                    tools
                }
            })
        };
        candidates.map_specs(|mut tools| {
            if let Some(schema) = structured_output_schema.clone() {
                tools.push(ToolSpec {
                    name: STRUCTURED_OUTPUT_TOOL.to_string(),
                    description: Some(
                        "Return your final answer as JSON matching the required schema. \
                         Call this exactly once, at the end."
                            .to_string(),
                    ),
                    parameters: schema,
                    exposure: ToolExposure::default(),

                    namespace: None,
                });
            }
            tools
        })
    }

    pub(super) fn bridge_projection_for_turn(
        &self,
        prepared: Option<&PreparedTurnTools>,
        structured_output_schema: Option<serde_json::Value>,
        messaging_grant: child_tool_projection::ChildMessagingGrant,
    ) -> Option<BridgeDeclarationProjection> {
        let mut projection = if let Some(override_tools) = &self.forked_tool_override {
            let mut bundle = override_tools.clone().child_safe_with_grant(
                child_tool_projection::ChildToolProjection::VerbatimMirror,
                messaging_grant,
            );
            if self.startup_hints.is_subagent {
                bundle = bundle.filter_for_subagent();
            }
            BridgeDeclarationProjection::fork(bundle)
        } else {
            let prepared = prepared?;
            let mut bundle = self.prepared_tool_bundle(prepared);
            if self.startup_hints.is_subagent {
                bundle = bundle.child_safe_with_grant(
                    child_tool_projection::ChildToolProjection::Rebuilt,
                    messaging_grant,
                );
            }
            BridgeDeclarationProjection::prepared(
                bundle,
                prepared
                    .mcp_specs
                    .iter()
                    .map(|spec| spec.name.clone())
                    .collect(),
            )
        };
        if let Some(schema) = structured_output_schema {
            projection.append_structured_output(schema);
        }
        let generation = self
            .mcp_state
            .try_lock()
            .map(|state| state.tool_catalog_generation())
            .unwrap_or(0);
        Some(projection.with_catalog_generation(generation))
    }
}

impl SessionActor {
    /// Ids of server searches whose result is still pending from the
    /// in-flight stream. A group qualifies when it is a Messages server group
    /// in the LivePending state (in the record and in the lifecycle map) and
    /// its producing exchange is still LiveBound. `validated_join` is the
    /// group's server_tool_use id (persistence.rs, group build). A read
    /// failure yields no ids, so the guard stays strict.
    async fn live_pending_server_search_ids(&self) -> Vec<String> {
        let Ok(read) = self.chat_state_handle.read_native_history().await else {
            return Vec::new();
        };
        let Some(checkpoint) = read.checkpoint else {
            return Vec::new();
        };
        checkpoint
            .ledger
            .groups
            .iter()
            .filter(|group| {
                group.family == "Messages"
                    && group.execution == "server"
                    && group.state == "LivePending"
                    && checkpoint.ledger.lifecycle.groups.get(&group.key) == Some(&group.state)
                    && checkpoint.source.producing_bindings.iter().any(|origin| {
                        origin.origin_ref == group.origin_ref
                            && checkpoint
                                .ledger
                                .lifecycle
                                .exchanges
                                .get(&origin.request)
                                .map(String::as_str)
                                == Some("LiveBound")
                    })
            })
            .filter_map(|group| group.validated_join.clone())
            .collect()
    }

    pub(super) async fn finalize_native_history_primary(
        &self,
        mut request: ConversationRequest,
        binding: &mut xai_chat_state::RequestTransportBinding,
    ) -> Result<ConversationRequest, acp::Error> {
        use xai_grok_sampling_types::conversation::native_search_history::*;
        use xai_grok_sampling_types::conversation::projection::{TargetRoute, model_boundary_class};
        let preparation = request.native_bound_preparation.clone().ok_or_else(|| {
            crate::sampling::error::local_error(
                "native_history_preparation_missing",
                "Selected primary has no issued preparation",
            )
        })?;
        let admission = request.search_admission.ok_or_else(|| {
            crate::sampling::error::local_error(
                "native_history_admission_missing",
                "Selected primary has no original admission",
            )
        })?;
        let route = TargetRoute::new(
            binding.config.api_backend.clone(),
            model_boundary_class(&binding.config.model),
            admission,
        );
        let completion = self
            .chat_state_handle
            .commit_native_history_projection(preparation, request.clone(), route)
            .await
            .map_err(|reason| {
                let code = match reason {
                    NativeUnavailable::StaleHistoryRace => "native_history_stale_race",
                    NativeUnavailable::StaleHistoryDurable => "native_history_stale_durable",
                    _ => "native_history_compound_refused",
                };
                xai_grok_telemetry::unified_log::warn(
                    "shell.native_history.refused",
                    Some(self.session_info.id.0.as_ref()),
                    Some(serde_json::json!({
                        "site": "commit_projection",
                        "branch": code,
                        "reason": format!("{reason:?}"),
                    })),
                );
                crate::sampling::error::local_error(
                    code,
                    format!("native compound projection refused: {reason:?}"),
                )
            })?;
        request.items = completion.send_after;
        let client = self
            .prepare_chat_completion_from_binding(binding, false)
            .await?;
        let (mut normalized, encoded) = client
            .finalize_conversation_messages(&request)
            .map_err(crate::sampling::error::map_sampling_err_to_acp)?;
        let carrier = NativeFinalCarrier::capture(encoded.as_bytes().into()).map_err(|reason| {
            xai_grok_telemetry::unified_log::warn(
                "shell.native_history.refused",
                Some(self.session_info.id.0.as_ref()),
                Some(serde_json::json!({
                    "site": "finalize_primary",
                    "branch": "native_history_carrier_refused",
                    "reason": format!("{reason:?}"),
                })),
            );
            crate::sampling::error::local_error(
                "native_history_carrier_refused",
                format!("native carrier refused: {reason:?}"),
            )
        })?;
        let post: std::sync::Arc<[u8]> = serde_json::to_vec(&normalized.items)
            .map_err(|_| {
                xai_grok_telemetry::unified_log::warn(
                    "shell.native_history.refused",
                    Some(self.session_info.id.0.as_ref()),
                    Some(serde_json::json!({
                        "site": "finalize_primary",
                        "branch": "native_history_post_refused",
                        "reason": "encode_failed",
                    })),
                );
                crate::sampling::error::local_error(
                    "native_history_post_refused",
                    "native send history could not be encoded",
                )
            })?
            .into();
        let accounting = completion.core.accounting.clone();
        let reporting_certificate = completion.certificate.clone();
        let plan = NativeHistoryPlan::checked_bound(
            completion.preparation,
            completion.certificate,
            NativeHistoryPlanInput {
                record: completion.send_record,
                input_history_bytes: completion.send_before,
                ledger_bytes: completion.send_ledger_bytes,
                lowering_request: &normalized,
                post_history_bytes: post,
                carrier,
                identities: Vec::new(),
                qualification: completion.core.accounting.qualification.clone(),
                core: completion.core,
            },
        )
        .map_err(|reason| {
            xai_grok_telemetry::unified_log::warn(
                "shell.native_history.refused",
                Some(self.session_info.id.0.as_ref()),
                Some(serde_json::json!({
                    "site": "finalize_primary",
                    "branch": "native_history_plan_refused",
                    "reason": format!("{reason:?}"),
                })),
            );
            crate::sampling::error::local_error(
                "native_history_plan_refused",
                format!("native plan refused: {reason:?}"),
            )
        })?;
        self.publish_native_history_accounting(
            &accounting,
            &reporting_certificate,
            "owning_primary",
        )
        .map_err(|reason| {
            xai_grok_telemetry::unified_log::warn(
                "shell.native_history.refused",
                Some(self.session_info.id.0.as_ref()),
                Some(serde_json::json!({
                    "site": "finalize_primary",
                    "branch": "native_history_reporting_refused",
                    "reason": format!("{reason:?}"),
                })),
            );
            crate::sampling::error::local_error(
                "native_history_reporting_refused",
                format!("native accounting report refused: {reason:?}"),
            )
        })?;
        normalized.native_history = Some(
            xai_grok_sampling_types::request_validation::NativeHistoryRequest::new(
                plan.context().clone(),
                Some(plan),
            ),
        );
        normalized.encoded = Some(encoded);
        Ok(normalized)
    }
}

#[cfg(test)]
thread_local! {
    pub(super) static M2_WINDOW_ABORT_HOOK: std::cell::RefCell<
        Option<(
            &'static str,
            tokio::sync::oneshot::Sender<()>,
            tokio::sync::oneshot::Receiver<()>,
        )>,
    > = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
async fn m2_test_window_abort_hook(site: &'static str) {
    let waiter = M2_WINDOW_ABORT_HOOK.with(|slot| {
        let mut guard = slot.borrow_mut();
        if let Some((target, ready_tx, resume_rx)) = guard.take() {
            if target == site {
                return Some((ready_tx, resume_rx));
            }
            *guard = Some((target, ready_tx, resume_rx));
        }
        None
    });
    if let Some((ready_tx, resume_rx)) = waiter {
        let _ = ready_tx.send(());
        let _ = resume_rx.await;
    }
}
