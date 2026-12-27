//! This module contains all compaction methods: manual `/compact`, auto-compact threshold checks, and inline auto-compact with auto-continue.
//! It also holds error-recovery compaction, preflight overflow detection, and checkpoint persistence.
//! These methods form a second `impl SessionActor` block that lives alongside the primary one in `acp_session.rs`.
use super::SessionActor;
use super::is_project_instructions;
use crate::extensions::notification::MODEL_FAMILY_SWITCH_COMPACT_BANNER;
use crate::session::compaction_config::{
    SUPPRESS_AUTH, SUPPRESS_NONE, SUPPRESS_STICKY, SUPPRESS_TURN, SUPPRESS_UNTIL_SUCCESS,
};
use crate::session::helpers::CompactionStateContext;
use crate::session::helpers::compaction_context::CompactionInputs;
use crate::session::helpers::compaction_context::to_system_reminder;
use crate::session::helpers::session_compact::{
    COMPACT_FAILED_PREFIX, CompactFailure, CompactOutput, CompactionOutcome, CompactionToolSurface,
    build_compaction_prompt, generate_session_compact, is_context_length_error,
    retain_session_asset_files,
};
use crate::session::persistence::PersistenceMsg;

use crate::session::two_pass::build_two_pass_pass1_history;
#[path = "compaction/operation.rs"]
mod operation;
#[path = "compaction/passes.rs"]
mod passes;
#[path = "compaction/prefix_reuse.rs"]
mod prefix_reuse;
#[path = "compaction/shake.rs"]
mod shake;
use agent_client_protocol as acp;
use operation::CompactionPin;
use std::sync::Arc;
use xai_chat_state::compaction_image_context::CompactionImageContext;
use xai_chat_state::compaction_utils::{
    CompactedHistoryInput, build_compacted_history, is_degenerate_summary,
    sanitize_compacted_history, validate_compacted_history,
};
use xai_grok_sampling_types::{
    ApiBackend, ConversationItem, ConversationRequest, build_messages_request,
    request_validation::RequestValidationError,
};
/// Prefix on the early-guard failure payloads below; the user-facing normalizer strips it (the renderer prepends its own headline).
const COMPACTION_FAILED_GUARD_PREFIX: &str = "Compaction failed: ";
/// The local error code of a compaction refused over a changed prefix (kp-compact-retry).
const PREFIX_CHANGED_CODE: &str = "compaction_prefix_changed";
/// Human-readable "next fire" for a scheduled loop in the compaction reminder.
fn format_loop_next_fire(
    next: chrono::DateTime<chrono::Utc>,
    now: chrono::DateTime<chrono::Utc>,
) -> String {
    let secs = next.signed_duration_since(now).num_seconds();
    if secs <= 0 {
        return "now".to_string();
    }
    if secs < 60 {
        return format!("in {secs}s");
    }
    let mins = secs / 60;
    if mins < 60 {
        return format!("in {mins}m");
    }
    let hours = mins / 60;
    if hours < 24 {
        return format!("in {hours}h");
    }
    next.format("%d %b %H:%M UTC").to_string()
}
/// Reserve for the prompt and generated summary (plus reasoning on Responses/Messages); 32_768 covers p99 of prod output (~20k p95).
const SUMMARY_BUDGET_RESERVE_TOKENS: u64 = 32_768;
/// Default percentage points below the auto-compact threshold at which prefire (background pass-1) starts.
/// The lead gives pass-1 runway to finish before the limit.
/// Override with `GROK_PREFIRE_LEAD_PERCENT`.
const DEFAULT_PREFIRE_LEAD_PERCENT: u64 = 10;
fn prefire_lead_percent() -> u64 {
    std::env::var("GROK_PREFIRE_LEAD_PERCENT")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_PREFIRE_LEAD_PERCENT)
}
/// Include tool arguments, signatures, attachments and discovery payloads.
fn fingerprint_prefix(items: &[ConversationItem]) -> xai_chat_state::CompactionSnapshot {
    xai_chat_state::CompactionSnapshot::of(items)
}
/// Local two-pass prefire is redundant when the compaction itself goes to the
/// provider server: codex family + Responses backend + the v2 flag on.
/// Fresh-written predicate (no session-level v2 E2E exists in either source repo);
/// see `codex_remote_compaction_v2_tests`.
fn codex_remote_compaction_v2_excludes_two_pass_prefire(
    model_family: Option<&str>,
    api_backend: ApiBackend,
    remote_compaction_v2_enabled: bool,
) -> bool {
    model_family.is_some_and(|family| family == "codex")
        && api_backend == ApiBackend::Responses
        && remote_compaction_v2_enabled
}
// Test hook: runs once, on the compaction task, right after the retention read and before the
// replace is sent, so a test can land a chat-state command inside that window deterministically.
#[cfg(test)]
thread_local! {
    pub(crate) static AFTER_RETENTION_READ: std::cell::RefCell<
        Option<Box<dyn FnOnce() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()>>>>>,
    > = const { std::cell::RefCell::new(None) };
}
// Test hook: runs once, on the compaction task, right after the history read that the summary
// is built from and before the summary call, so a test can land a chat-state command inside the
// summary window deterministically (kp-compact-summary).
#[cfg(test)]
thread_local! {
    pub(crate) static AFTER_HISTORY_READ: std::cell::RefCell<
        Option<Box<dyn FnOnce() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()>>>>>,
    > = const { std::cell::RefCell::new(None) };
}
#[cfg(test)]
#[path = "compaction_codex_remote_v2_tests.rs"]
mod codex_remote_compaction_v2_tests;
#[cfg(test)]
#[path = "compaction_two_pass_prefire_helper_tests.rs"]
mod two_pass_prefire_helper_tests;

/// Maps the fork `ResponseUsage` returned by a Codex remote compaction v2 completion into the
/// session ledger's `TokenUsage` (same fold path as the main loop: `record_model_call_usage`
/// → `UsageSummary::from_ledger` → `usage.json`).
fn codex_compaction_v2_token_usage(
    usage: &async_openai::types::responses::ResponseUsage,
) -> xai_grok_sampling_types::TokenUsage {
    xai_grok_sampling_types::TokenUsage {
        prompt_tokens: usage.input_tokens,
        completion_tokens: usage.output_tokens,
        total_tokens: usage.total_tokens,
        reasoning_tokens: usage.output_tokens_details.reasoning_tokens,
        cached_prompt_tokens: usage.input_tokens_details.cached_tokens,
        cache_creation_prompt_tokens: usage
            .input_tokens_details
            .cache_write_tokens
            .map(|v| v.max(0) as u32)
            .unwrap_or(0),
        cache_creation_5m_input_tokens: 0,
        cache_creation_1h_input_tokens: 0,
    }
}
#[cfg(test)]
#[path = "compaction_verbatim_input_tests.rs"]
mod verbatim_input_tests;
impl SessionActor {
    /// Two-pass is active for this session when the flag resolved on at build and the agent is not one that keeps its single short self-summary.
    pub(crate) fn two_pass_active(&self) -> bool {
        let agent = self.agent.borrow();
        agent.compaction_policy().two_pass_enabled
    }
    /// The catalog model family of `model`, or `None` when the model is unlisted.
    /// The worktree has no per-config `provider` field, so the codex gate resolves the
    /// family from the catalog (precedent: `reconstruct_full_config`).
    pub(crate) fn codex_model_family(
        &self,
        model: &str,
    ) -> Option<xai_grok_sampling_types::ModelFamily> {
        let models = self.models_manager.models();
        crate::agent::remote_config::resolve_catalog_key(
            &models,
            &acp::ModelId::new(model.to_owned()),
        )
        .and_then(|catalog_id| {
            models
                .get(catalog_id.0.as_ref())
                .and_then(|entry| entry.info.model_family)
        })
    }
    pub(super) async fn prepare_compaction_tool_surface(
        &self,
        binding: &xai_chat_state::RequestTransportBinding,
    ) -> Result<CompactionToolSurface, acp::Error> {
        let hosted_tools = self.captured_hosted_tools();
        let (prepared, _) = self.prepare_native_tool_candidates_timed().await;
        let projection = self
            .bridge_projection_for_turn(
                Some(&prepared),
                None,
                super::child_tool_projection::ChildMessagingGrant::Ungranted,
            )
            .ok_or_else(|| {
                acp::Error::internal_error().data("native compaction projection is unavailable")
            })?;
        let tools = projection.candidates().select_for_row(&binding.config);
        let mut request = ConversationRequest::default().with_tools(tools);
        request.search_admission = Some(xai_grok_sampling_types::SearchAdmission::for_row(
            binding.config.supports_search_tool,
            &request.tools,
        ));
        request.tool_search = binding.config.tool_search;
        request.responses_dialect = binding.config.responses_dialect;
        self.project_bound_bridge_declarations(&mut request, binding, &projection)
            .map_err(|error| {
                acp::Error::internal_error().data(format!(
                    "native compaction tool preparation failed: {error}",
                ))
            })?;
        Ok(CompactionToolSurface {
            tools: request.tools,
            hosted_tools,
            search_admission: request.search_admission,
        })
    }

    #[cfg(test)]
    async fn two_pass_sample(&self, history: Vec<ConversationItem>) -> Option<CompactOutput> {
        let binding = self.capture_turn_history().await?.0.binding;
        self.sample_prefire(history, binding).await.ok()
    }

    #[cfg(test)]
    async fn sample_prefire(
        &self,
        history: Vec<ConversationItem>,
        mut binding: xai_chat_state::RequestTransportBinding,
    ) -> Result<CompactOutput, CompactFailure> {
        #[cfg(test)]
        binding_tests::after_capture(self, &binding).await;
        #[cfg(test)]
        let sampling_config = self.reconstruct_full_config_from_binding(&binding).await;
        #[cfg(test)]
        binding_tests::record_reconstruction(&sampling_config);
        let client = self
            .prepare_chat_completion_from_binding(&mut binding, false)
            .await
            .map_err(CompactFailure::Deterministic)?;
        let tool_surface = self
            .prepare_compaction_tool_surface(&binding)
            .await
            .map_err(CompactFailure::Deterministic)?;
        let compaction_tool_tokens =
            xai_chat_state::estimate_tool_specs_tokens(&tool_surface.tools);
        let wall_clock_budget_secs = self
            .agent
            .borrow()
            .compaction_policy()
            .wall_clock_budget_secs;
        #[cfg(test)]
        binding_tests::record_inputs(binding_tests::GeneratorInputs {
            site: "two-pass",
            history: history.clone(),
            tools: tool_surface.tools.clone(),
            hosted: tool_surface.hosted_tools.clone(),
            token_kind: "specs",
            token_input: serde_json::to_value(&tool_surface.tools).unwrap(),
            tool_tokens: compaction_tool_tokens,
            config: sampling_config.clone(),
            client_backend: client.api_backend(),
            idle_timeout: self.inference_idle_timeout,
            wall_clock_budget_secs,
            tool_choice: self.compaction.tool_choice,
        });
        let cancel = self.compaction.cancel.ticket().token();
        Box::pin(generate_session_compact(
            history,
            compaction_tool_tokens,
            tool_surface,
            client,
            self.session_info.id.clone(),
            &binding.config,
            self.inference_idle_timeout,
            wall_clock_budget_secs,
            self.compaction.tool_choice,
            &cancel,
        ))
        .await
    }
    /// Per-turn prefire decision: usage has reached `threshold - lead` (so there is still runway before the hard auto-compact line at `threshold`).
    pub(crate) async fn should_prefire_two_pass(&self) -> bool {
        if self.compaction.is_suppressed() {
            return false;
        }
        let sampling_cfg = self.chat_state_handle.get_sampling_config().await;
        // Divergence from OG (documented): OG excludes prefire for every codex
        // session (its flag-off fallback is the v1 unary endpoint, which the
        // worktree does not model). Here the exclusion fires only when the v2
        // path actually applies — codex family + Responses + flag on — so flag
        // off (or a non-Responses codex model) stays on local compaction, whose
        // prefire remains valid.
        if let Some(cfg) = sampling_cfg.as_ref()
            && codex_remote_compaction_v2_excludes_two_pass_prefire(
                self.codex_model_family(cfg.model.as_str())
                    .map(xai_grok_sampling_types::ModelFamily::as_str),
                cfg.api_backend.clone(),
                self.agent.borrow().compaction_policy().remote_compaction_v2,
            )
        {
            return false;
        }
        let Some(cw) = sampling_cfg.as_ref().map(|c| c.context_window.get()) else {
            return false;
        };
        let estimated_total = self.chat_state_handle.get_estimated_total_tokens().await;
        let threshold = self.compaction.threshold_percent.get() as u64;
        let start_pct = threshold.saturating_sub(prefire_lead_percent());
        xai_token_estimation::exceeds_threshold(estimated_total, cw, start_pct as u8)
            && !xai_token_estimation::exceeds_threshold(estimated_total, cw, threshold as u8)
    }
}
pub(crate) struct AutoCompactTriggerInfo {
    pub tokens_used: u64,
    pub context_window: u64,
    pub percentage: u8,
    pub reason_override: Option<&'static str>,
}
/// The "always fits" lossy summarization budget (~70% of window, minus tool definitions); shared by the ladder's Lossy step and the cold Lossy start.
fn lossy_input_budget(context_window: u64, tool_tokens: u64) -> u64 {
    (context_window.saturating_mul(7) / 10).saturating_sub(tool_tokens)
}
/// Verbatim-fitted budget: leave room for the summary prompt plus tool-definition prefix.
fn fitted_input_budget(context_window: u64, tool_tokens: u64) -> u64 {
    context_window
        .saturating_sub(SUMMARY_BUDGET_RESERVE_TOKENS)
        .saturating_sub(tool_tokens)
}
/// Input ladder: verbatim, then verbatim fitted, then lossy.
#[derive(Clone, Copy, Debug, PartialEq, Eq, strum::AsRefStr, strum::IntoStaticStr)]
#[strum(serialize_all = "snake_case")]
enum CompactInputStage {
    Verbatim,
    VerbatimFitted,
}
/// Same image budget then tool-result prune a live turn request uses.
pub(super) async fn apply_turn_image_budget_and_prune(
    chat_state: &xai_chat_state::ChatStateHandle,
    config: &xai_grok_sampling_types::SamplingConfig,
    items: Vec<ConversationItem>,
) -> Vec<ConversationItem> {
    let items =
        xai_chat_state::image_budget::apply_image_budget(items, config.max_request_bytes).items;
    chat_state
        .apply_turn_request_pruning_at(items, Some(config.context_window))
        .await
}
/// Start fitted when the (already image-budgeted and pruned) estimate cannot leave room for tools + summary.
fn start_verbatim_compact_turns(
    turns: Vec<ConversationItem>,
    tool_tokens: u64,
    context_window: u64,
) -> (Vec<ConversationItem>, CompactInputStage) {
    let estimate = xai_chat_state::estimate_conversation_tokens(&turns);
    let budget = fitted_input_budget(context_window, tool_tokens);
    if estimate > budget {
        tracing::info!(
            estimate,
            budget,
            "verbatim compact estimate exceeds fitted budget; starting at verbatim_fitted"
        );
        (
            xai_chat_state::compaction_utils::fit_conversation_to_budget(turns, budget),
            CompactInputStage::VerbatimFitted,
        )
    } else {
        (turns, CompactInputStage::Verbatim)
    }
}
/// Why auto-compaction was suppressed after a deterministic failure.
/// [`SuppressReason::as_str`] is a stable telemetry value (BQ/OTLP/dashboards key off it); don't rename the strings.
#[derive(Clone, Copy, PartialEq, Eq, Debug, strum::AsRefStr, strum::IntoStaticStr)]
#[strum(serialize_all = "snake_case")]
pub(crate) enum SuppressReason {
    CreditBlock,
    Size,
    Auth,
    Schema,
    Other,
}
impl SuppressReason {
    /// `size` and `schema` get [`SUPPRESS_STICKY`]: cleared only on a context-budget change.
    /// `credit_block` gets [`SUPPRESS_UNTIL_SUCCESS`]: wait for a model `200`.
    /// `auth` gets [`SUPPRESS_AUTH`]: cleared on login/token refresh, not on a `200` (an over-window session never gets one).
    fn suppress_state(self) -> u8 {
        match self {
            SuppressReason::Size | SuppressReason::Schema => SUPPRESS_STICKY,
            SuppressReason::CreditBlock => SUPPRESS_UNTIL_SUCCESS,
            SuppressReason::Auth => SUPPRESS_AUTH,
            SuppressReason::Other => SUPPRESS_TURN,
        }
    }
}
/// Splice the preserved prefix (`conversation[0..prefix_len]`) onto the compacted suffix, dropping the suffix's leading System.
/// If the prefix already has an AGENTS.md item, drop the suffix's re-injected AGENTS.md too (else the model sees it twice).
/// Returns `Err(compacted_history)` unchanged when `prefix_len` is 0 or out of range.
fn preserve_inherited_prefix(
    conversation: &[ConversationItem],
    compacted_history: Vec<ConversationItem>,
    prefix_len: usize,
) -> Result<Vec<ConversationItem>, Vec<ConversationItem>> {
    if prefix_len == 0 {
        return Err(compacted_history);
    }
    let Some(inherited) = conversation.get(..prefix_len) else {
        return Err(compacted_history);
    };
    let drop_reinjected_agents_md = inherited.iter().any(is_project_instructions);
    let mut preserved = inherited.to_vec();
    let child_items = compacted_history
        .into_iter()
        .skip_while(|i| matches!(i, ConversationItem::System(_)))
        .filter(|i| !(drop_reinjected_agents_md && is_project_instructions(i)));
    preserved.extend(child_items);
    Ok(preserved)
}
/// Project the token count a re-pinned (preserved) history would reseed to.
/// The release decision then compares against the same threshold the auto-compact trigger applies next turn.
/// The conversation only grows, so this under-estimates the reseed (a lower bound) and can lean toward preserve.
fn project_preserved_reseed_tokens(
    preserved_estimate: u64,
    tokens_before: u64,
    full_conv_estimate: u64,
) -> u64 {
    let ratio = tokens_before as f64 / full_conv_estimate.max(1) as f64;
    ((preserved_estimate as f64 * ratio).round() as u64).min(tokens_before)
}
impl SessionActor {
    /// The journal may roll or change owners between calls.
    pub(crate) fn get_transcript_path(&self) -> Option<String> {
        let dir = crate::session::persistence::session_dir(&self.session_info);
        crate::session::SessionTranscriptReader::published_segment(&dir)
            .map(|path| path.to_string_lossy().into_owned())
    }
    /// Take the old memory image privately. Do not launch work or charge a
    /// compaction until the matching journal receipt has arrived.
    async fn memory_before_compaction(
        &self,
        total_tokens: u64,
        context_window: u64,
        next_count: u64,
    ) -> Option<super::MemoryFlushSnapshot> {
        if self.agent.borrow().compaction_policy().memory_flush_enabled
            && xai_grok_memory::flush::should_flush(
                total_tokens,
                context_window,
                self.compaction.threshold_percent.get(),
                &self.memory.flush_config,
                self.memory
                    .last_flush_compaction
                    .load(std::sync::atomic::Ordering::Relaxed),
                next_count,
            )
        {
            Some(self.snapshot_memory_flush_state().await)
        } else {
            None
        }
    }

    fn flush_after_receipt(
        self: &Arc<Self>,
        snapshot: super::MemoryFlushSnapshot,
        count: u64,
        trigger: &'static str,
    ) {
        let worker = self.compaction.cancel.worker();
        let ticket = self.compaction.cancel.ticket();
        let stop = ticket.token();
        let session = self.clone();
        tokio::task::spawn_local(worker.scope(async move {
            tokio::select! {
                biased;
                _ = stop.cancelled() => {}
                flushed = session.run_memory_flush(trigger, Some(snapshot)) => {
                    if flushed {
                        ticket.with_current(|| session.memory.last_flush_compaction
                            .fetch_max(count, std::sync::atomic::Ordering::Relaxed));
                    }
                }
            }
        }));
    }
    /// Tag the current `session.compact` span with `mode` (and `detail`, for `segments`), the A/B variant key for grouping outcomes in telemetry.
    fn record_compaction_variant(&self) {
        let mode = self.compaction.compaction_mode;
        let span = tracing::Span::current();
        span.record("mode", tracing::field::display(mode));
        if let Some(detail) = mode.segment_detail() {
            span.record("detail", tracing::field::display(detail));
        }
    }
    /// Handle a manual `/compact`: summarize the conversation so the context shrinks.
    #[tracing::instrument(
        name = "session.compact",
        skip_all,
        fields(
            session_id = %self.session_info.id.0,
            trigger = "manual",
            mode = tracing::field::Empty,
            detail = tracing::field::Empty,
            pre_tokens = tracing::field::Empty,
            post_tokens = tracing::field::Empty,
            success = tracing::field::Empty,
            error = tracing::field::Empty,
        )
    )]

    pub(crate) async fn run_compact_pinned(
        self: &Arc<Self>,
        pin: Option<CompactionPin>,
    ) -> Result<(), acp::Error> {
        self.record_compaction_variant();
        let total_tokens = self.chat_state_handle.get_total_tokens().await;
        tracing::Span::current().record("pre_tokens", total_tokens as i64);

        if let Err(e) = self
            .run_compact_inner(
                pin,
                xai_grok_telemetry::events::CompactionTrigger::Manual,
                false,
            )
            .await
        {
            let span = tracing::Span::current();
            span.record("success", false);
            span.record("error", e.to_string().as_str());
            let kind = crate::session::helpers::session_compact::compact_error_kind(&e)
                .unwrap_or(crate::session::helpers::session_compact::CompactErrorKind::Failed);
            let detail =
                Self::user_facing_compact_error(&crate::sampling::error::acp_error_message(&e));
            let mut data =
                crate::session::helpers::session_compact::compact_error_data(kind, &detail);
            if let Some(code) = crate::sampling::error::error_code_from_data(&e)
                && let Some(fields) = data.as_object_mut()
            {
                fields.insert(
                    crate::sampling::error::ERROR_CODE_DATA_KEY.to_owned(),
                    code.into(),
                );
            }
            return Err(e.data(data));
        }
        use crate::extensions::notification::SessionUpdate as XaiSessionUpdate;
        let tokens_after = self.chat_state_handle.get_total_tokens().await;
        let span = tracing::Span::current();
        span.record("post_tokens", tokens_after as i64);
        span.record("success", true);
        self.send_xai_notification(XaiSessionUpdate::AutoCompactCompleted {
            tokens_before: Some(total_tokens),
            tokens_after,
            elapsed_ms: None,
            summary_preview: None,
        })
        .await;
        self.emit_status_snapshot_detached();
        Ok(())
    }
    async fn emit_compact_cancelled(&self, auto_trigger: bool) -> Result<(), acp::Error> {
        if auto_trigger {
            use crate::extensions::notification::SessionUpdate as XaiSessionUpdate;
            self.send_xai_notification(XaiSessionUpdate::AutoCompactCancelled {
                reason: crate::extensions::notification::AutoCompactCancelReason::UserCancelled,
            })
            .await;
        }
        Err(crate::session::helpers::session_compact::CompactFailure::cancelled_error())
    }
    /// Suppress AUTO compaction after a deterministic failure.
    /// Emits telemetry and one notification per transition; manual `/compact` is exempt.
    /// Only `Other` shows `detail`; the canned reasons are already actionable.
    async fn suppress_auto_compaction(
        &self,
        reason: SuppressReason,
        detail: &str,
        estimated_tokens: u64,
        context_window: u64,
    ) {
        let new_state = reason.suppress_state();
        if self
            .compaction
            .auto_compact_suppressed
            .compare_exchange(
                SUPPRESS_NONE,
                new_state,
                std::sync::atomic::Ordering::Relaxed,
                std::sync::atomic::Ordering::Relaxed,
            )
            .is_ok()
        {
            tracing::warn!(
                suppress_reason = reason.as_ref(),
                estimated_tokens,
                context_window,
                "auto-compaction suppressed after deterministic compaction failure"
            );
            xai_grok_telemetry::session_ctx::log_event(
                xai_grok_telemetry::events::AutoCompactSuppressed {
                    reason: reason.into(),
                    estimated_tokens,
                    context_window,
                },
            );
            self.send_xai_notification(
                crate::extensions::notification::SessionUpdate::AutoCompactFailed {
                    error: Self::suppress_notification_message(reason, detail),
                },
            )
            .await;
        }
    }
    /// Text for the suppression notification, canned per reason; `Other` carries the real error.
    /// Starts lowercase; the renderer prepends its own headline.
    fn suppress_notification_message(reason: SuppressReason, detail: &str) -> String {
        match reason {
            SuppressReason::CreditBlock => {
                "out of credits or over your spending limit. Add credits and retry.".to_string()
            }
            SuppressReason::Auth => {
                "authentication problem — re-authenticate using /login and retry.".to_string()
            }
            SuppressReason::Size => "this conversation is too large to compact.".to_string(),
            SuppressReason::Schema => "this conversation can't be summarized.".to_string(),
            SuppressReason::Other => Self::failure_with_retry_guidance(detail),
        }
    }
    /// Retry/new-session guidance headline, normalized detail on its own line.
    /// Shared by the `Other` suppress arm and the transient failure; both retry on the next turn.
    fn failure_with_retry_guidance(detail: &str) -> String {
        const RETRY_GUIDANCE: &str =
            "it'll retry on the next turn, or start a new session using /new.";
        let detail = Self::user_facing_compact_error(detail);
        if detail.is_empty() {
            RETRY_GUIDANCE.to_string()
        } else {
            format!("{RETRY_GUIDANCE}\n{detail}")
        }
    }
    /// Map a deterministic failure's error text to a fixed, content-free [`SuppressReason`] (drives telemetry and the sticky-vs-per-turn scope).
    fn classify_suppress_reason(error_msg: &str) -> SuppressReason {
        let m = error_msg.to_ascii_lowercase();
        if m.contains("spending-limit")
            || m.contains("spending limit")
            || m.contains("out of credits")
            || m.contains("usage balance exhausted")
            || m.contains("usage limit reached")
        {
            SuppressReason::CreditBlock
        } else if is_context_length_error(&m) {
            SuppressReason::Size
        } else if m.contains("status 401") || m.contains("unauthorized") {
            SuppressReason::Auth
        } else if m.contains("invalid_request_error") {
            SuppressReason::Schema
        } else {
            SuppressReason::Other
        }
    }
    /// Strip the known internal prefixes (wrappers nest), then apply the shared normalize sequence ([`normalize_compact_detail`]).
    fn user_facing_compact_error(raw: &str) -> String {
        use crate::session::helpers::session_compact::normalize_compact_detail;
        const INTERNAL_PREFIXES: &[&str] = &[
            COMPACT_FAILED_PREFIX,
            COMPACTION_FAILED_GUARD_PREFIX,
            xai_grok_compaction::sampler::SAMPLER_BUILD_FAILED_PREFIX,
            xai_grok_compaction::sampler::SAMPLER_START_FAILED_PREFIX,
        ];
        let mut rest = raw.trim();
        loop {
            let Some(prefix) = INTERNAL_PREFIXES.iter().find(|p| {
                rest.as_bytes()
                    .get(..p.len())
                    .is_some_and(|head| head.eq_ignore_ascii_case(p.as_bytes()))
            }) else {
                break;
            };
            let Some(stripped) = rest.get(prefix.len()..) else {
                break;
            };
            rest = stripped.trim_start();
        }
        normalize_compact_detail(rest)
    }
    /// True for an auth/401 compact failure; callers abort the turn for a reauth resubmit instead of sampling oversized.
    pub(crate) fn is_auth_compact_error(err: &acp::Error) -> bool {
        matches!(
            Self::classify_suppress_reason(&crate::sampling::error::acp_error_message(err)),
            SuppressReason::Auth
        )
    }
    /// Terminal auth compact failure: emit RetryState auth (reauth stash) and auth_required.
    /// Separate from `AutoCompactFailed` (user-facing); this aborts the turn.
    pub(crate) async fn surface_compact_auth_failure(&self, err: acp::Error) -> acp::Error {
        use crate::extensions::notification::SessionUpdate as XaiSessionUpdate;
        use crate::extensions::notification::UNAUTHORIZED_NEEDLE;
        let detailed = crate::sampling::error::acp_error_message(&err);
        let message = if detailed.to_ascii_lowercase().contains("unauthorized") {
            detailed
        } else {
            format!(
                "{UNAUTHORIZED_NEEDLE}: compaction failed — re-authenticate with /login \
                 and retry. ({detailed})"
            )
        };
        tracing::warn!(
            session_id = %self.session_info.id.0,
            error = %message,
            "auto-compact auth failure: aborting turn for re-auth"
        );
        xai_grok_telemetry::unified_log::warn(
            "auto-compact auth failure: aborting turn for re-auth",
            Some(self.session_info.id.0.as_ref()),
            Some(serde_json::json!({
                "message": crate::util::truncate(&message, 300),
            })),
        );
        self.send_xai_notification(XaiSessionUpdate::RetryState(
            crate::extensions::notification::RetryState::Failed {
                error_type: "auth".to_string(),
                message: message.clone(),
            },
        ))
        .await;
        acp::Error::auth_required().data(crate::sampling::error::terminal_error_data(
            message,
            Some(401),
            xai_grok_sampler::SamplingErrorKind::Auth,
        ))
    }
    /// Clear [`SUPPRESS_AUTH`] on login/token refresh (credit suppress waits for a 200).
    pub(crate) fn clear_auth_compact_suppression(&self) {
        let _ = self.compaction.auto_compact_suppressed.compare_exchange(
            SUPPRESS_AUTH,
            SUPPRESS_NONE,
            std::sync::atomic::Ordering::Relaxed,
            std::sync::atomic::Ordering::Relaxed,
        );
    }
    /// Credit or auth suppress; a model switch cannot clear these.
    fn is_account_state_suppressed(&self) -> bool {
        matches!(
            self.compaction
                .auto_compact_suppressed
                .load(std::sync::atomic::Ordering::Relaxed),
            SUPPRESS_UNTIL_SUCCESS | SUPPRESS_AUTH
        )
    }
    /// Choose the post-compaction history for a forked session.
    /// Re-pin the inherited prefix, or release it when re-pinning would leave the fork at/over the auto-compact threshold.
    /// Defer release until the actor acknowledges the final image.
    fn resolve_forked_compacted_history(
        &self,
        full_conv: &[ConversationItem],
        compacted_history: Vec<ConversationItem>,
        prefix_len: usize,
        tokens_before: u64,
        context_window: u64,
    ) -> (Vec<ConversationItem>, bool) {
        let compacted_len = compacted_history.len();
        let release_candidate = compacted_history.clone();
        match preserve_inherited_prefix(full_conv, compacted_history, prefix_len) {
            Ok(preserved) => {
                let projected_preserved = project_preserved_reseed_tokens(
                    xai_chat_state::estimate_conversation_tokens(&preserved),
                    tokens_before,
                    xai_chat_state::estimate_conversation_tokens(full_conv),
                );
                if xai_token_estimation::exceeds_threshold(
                    projected_preserved,
                    context_window,
                    self.compaction.threshold_percent.get(),
                ) {
                    tracing::info!(
                        session_id = %self.session_info.id.0,
                        prefix_len,
                        projected_preserved,
                        "compaction: releasing inherited prefix under pressure"
                    );
                    (release_candidate, true)
                } else {
                    tracing::info!(
                        session_id = %self.session_info.id.0,
                        prefix_len,
                        compacted_len,
                        "Preserving inherited prefix across compaction"
                    );
                    (preserved, false)
                }
            }
            Err(original) => {
                tracing::warn!(
                    session_id = %self.session_info.id.0,
                    prefix_len,
                    conversation_len = full_conv.len(),
                    "Inherited prefix invalid, using compacted history as-is"
                );
                (original, false)
            }
        }
    }
    pub(crate) async fn budget_gate_before_sample(
        self: &Arc<Self>,
        may_compact: bool,
    ) -> Result<(), acp::Error> {
        let Some((tokens, window)) = self.over_context_budget().await else {
            return Ok(());
        };
        if !may_compact || self.compaction.is_suppressed() {
            return Err(Self::over_budget_refusal(tokens, window));
        }
        let trigger = AutoCompactTriggerInfo {
            tokens_used: tokens,
            context_window: window,
            percentage: xai_token_estimation::usage_percentage_u8(tokens, window),
            reason_override: None,
        };
        if let Err(e) = self.run_compact_only(trigger, false).await {
            if crate::sampling::error::error_code_from_data(&e) == Some("compact_refused") {
                return Err(e);
            }
            tracing::error!(error = %e, "Budget-gate compaction failed");
            if Self::is_auth_compact_error(&e) {
                return Err(self.surface_compact_auth_failure(e).await);
            }
        }
        match self.over_context_budget().await {
            None => Ok(()),
            Some((tokens, window)) => Err(Self::over_budget_refusal(tokens, window)),
        }
    }

    /// kp-disc (formal hybrid): compaction must never drop live pending Discovery groups
    /// (`AwaitResults` / `ContinueOriginal`). Append any protected items missing from the
    /// compacted candidate (matched by item digest in order) so the rewrite preserves them.
    ///
    /// `history_len` is the length of the history read the compacted candidate was built from.
    /// Only pending items before it are retained here: whatever landed after that read is the
    /// accepted tail, which the retry carries in order, so retaining it
    /// here as well would add it twice.
    async fn retain_live_pending_discovery_items(
        &self,
        history: &mut Vec<ConversationItem>,
        history_len: usize,
    ) {
        let pending = self
            .chat_state_handle
            .live_pending_discovery_items(history_len)
            .await;
        #[cfg(test)]
        if let Some(hook) = AFTER_RETENTION_READ.with(|slot| slot.borrow_mut().take()) {
            hook().await;
        }
        if pending.is_empty() {
            return;
        }
        let item_digest = |item: &ConversationItem| serde_json::to_vec(item).ok();
        let mut cursor = 0usize;
        for item in pending {
            let Some(want) = item_digest(&item) else {
                history.push(item);
                continue;
            };
            if let Some(pos) = history
                .iter()
                .skip(cursor)
                .position(|existing| item_digest(existing).as_deref() == Some(want.as_slice()))
            {
                cursor += pos + 1;
            } else {
                history.push(item);
                cursor = history.len();
            }
        }
    }

    /// `(estimated tokens, context window)` when the history is over the window.
    async fn over_context_budget(&self) -> Option<(u64, u64)> {
        let estimated = self.chat_state_handle.get_estimated_total_tokens().await;
        let window = self
            .chat_state_handle
            .get_sampling_config()
            .await?
            .context_window
            .get();
        (estimated > window).then_some((estimated, window))
    }

    /// kp-bud (d): the visible refuse.
    fn over_budget_refusal(tokens: u64, window: u64) -> acp::Error {
        tracing::warn!(
            estimated_total = tokens,
            context_window = window,
            "CONTEXT_BUDGET_REFUSED: the history is over the context window and was not compacted"
        );
        crate::sampling::error::local_error(
            "context_budget_exceeded",
            format!(
                "the conversation is over the model's context window ({tokens} estimated tokens, \
                 window {window}) and could not be compacted, so the request was not sent; run \
                 /compact or rewind"
            ),
        )
    }

    /// kp-bud (b): memory did not take the compacted history (the storage did not acknowledge
    /// it, or its native authority moved). The session is not compacted; the caller's budget
    /// gate decides whether the next sample may run.
    fn unacked_compaction_error() -> acp::Error {
        crate::sampling::error::local_error(
            "compaction_not_committed",
            "compaction did not commit to the session history; the session was not compacted",
        )
    }

    /// kp-compact-retry: memory no longer starts with the history the summary was built from (a
    /// retained prune or a cancel insert rewrote it while the summary ran), so the replace was
    /// refused and the session was not compacted.
    fn prefix_changed_compaction_error() -> acp::Error {
        crate::sampling::error::local_error(
            PREFIX_CHANGED_CODE,
            "compaction_prefix_changed: the session history changed while compaction ran; the session was not compacted",
        )
    }

    #[cfg(test)]
    async fn projected_caps_ok(
        &self,
        history: &[ConversationItem],
    ) -> Result<(), RequestValidationError> {
        let config = self.chat_state_handle.get_sampling_config().await.unwrap();
        self.check_compacted_prefix(history, &config, &CompactionToolSurface::default(), None)
    }

    fn check_compacted_prefix(
        &self,
        history: &[ConversationItem],
        config: &xai_grok_sampling_types::SamplingConfig,
        surface: &CompactionToolSurface,
        client: Option<&xai_grok_sampler::SamplingClient>,
    ) -> Result<(), RequestValidationError> {
        let request = xai_grok_sampling_types::HistoryProjector::compile_prefix(
            config,
            ConversationRequest {
                items: history.to_vec(),
                tools: surface.tools.clone(),
                hosted_tools: surface.hosted_tools.clone(),
                search_admission: surface.search_admission,
                x_grok_conv_id: Some(self.session_info.id.to_string()),
                x_grok_session_id: Some(self.session_info.id.to_string()),
                ..Default::default()
            },
            xai_grok_sampling_types::PrefixPurpose::Main,
        );
        if let Some(client) = client {
            return client.check_compacted_messages_caps(request);
        }
        let projected = build_messages_request(&request);
        xai_grok_sampling_types::request_validation::check_messages_request_caps(&projected)
    }

    /// apex-ayl.89 (C1-lite): the fail-loud contract for a pre-install
    /// request-limit failure — nothing is persisted, nothing replaced.
    /// The ordering below is BINDING (fix-pass 1 M1): on the AUTO trigger
    /// the `AutoCompactFailed` notification goes out BEFORE the sticky
    /// suppression store — the `run_compact_only` Err arm's
    /// `!cancelled && !is_suppressed()` gate (compaction_config.rs:189)
    /// would otherwise silence it. Manual trigger: no notification — the
    /// Err already surfaces through the slash path, which never consults
    /// the suppression gate (no double-emit anywhere: by the time any Err
    /// reaches that arm, the sticky store has run).
    async fn reject_over_cap_install(
        &self,
        e: &RequestValidationError,
        auto_trigger: bool,
    ) -> acp::Error {
        use crate::extensions::notification::SessionUpdate as XaiSessionUpdate;
        tracing::error!(
            session_id = %self.session_info.id,
            error = %e,
            "compaction: candidate history violates the wire request limits — \
             install rejected, session not compacted"
        );
        let detail = format!(
            "compaction produced a history that violates the wire request limits \
             ({e}); session not compacted — rewind to before compaction; \
             reduce the candidate size before retrying /compact"
        );
        let acp_error = acp::Error::internal_error().data(detail);
        if auto_trigger {
            self.send_xai_notification(XaiSessionUpdate::AutoCompactFailed {
                error: Self::failure_with_retry_guidance(
                    &crate::sampling::error::acp_error_message(&acp_error),
                ),
            })
            .await;
        }
        self.compaction
            .auto_compact_suppressed
            .store(SUPPRESS_STICKY, std::sync::atomic::Ordering::Relaxed);
        acp_error
    }
    #[tracing::instrument(
        name = "session.compact_inner",
        skip_all,
        fields(
            session_id = %self.session_info.id.0,
            compaction_tokens_before = tracing::field::Empty,
            compaction_tokens_after = tracing::field::Empty,
            compaction_summary_chars = tracing::field::Empty,
            compaction_degenerate_rejections = tracing::field::Empty,
            compaction_input_overflow_rejections = tracing::field::Empty,
            compaction_deterministic_rejections = tracing::field::Empty,
            compaction_transient_rejections = tracing::field::Empty,
            compaction_attempts = tracing::field::Empty,
            compaction_trigger = tracing::field::Empty,
            compaction_trigger_pct = tracing::field::Empty,
            compaction_threshold_pct = tracing::field::Empty,
            compaction_outcome = tracing::field::Empty,
            compaction_failure_reason = tracing::field::Empty,
            compaction_stop_reason = tracing::field::Empty,
            compaction_ttft_ms = tracing::field::Empty,
            compaction_stream_ms = tracing::field::Empty,
            compaction_delta_count = tracing::field::Empty,
            compaction_itl_max_ms = tracing::field::Empty,
            compaction_two_pass_used = tracing::field::Empty,
            compaction_prefire_hit = tracing::field::Empty,
            compaction_pass2_latency_ms = tracing::field::Empty,
            compaction_prefire_waited_ms = tracing::field::Empty,
            compaction_prefire_stale = tracing::field::Empty,
            compaction_prefix_released = tracing::field::Empty,
        )
    )]

    async fn run_compact_inner(
        self: &Arc<Self>,
        pin: Option<CompactionPin>,
        trigger: xai_grok_telemetry::events::CompactionTrigger,
        lossy_input: bool,
    ) -> Result<(), acp::Error> {
        let mut pin = pin.ok_or_else(Self::unacked_compaction_error)?;
        pin.check(self).await?;
        if pin.items.is_empty() {
            return Err(acp::Error::internal_error().data(format!(
                "{COMPACTION_FAILED_GUARD_PREFIX}conversation is empty"
            )));
        }
        let cancel = pin.stop.token();
        let auto_trigger = matches!(trigger, xai_grok_telemetry::events::CompactionTrigger::Auto);
        if auto_trigger
            && !self
                .compaction
                .prefire
                .claim(pin.turn.head, pin.stop.generation())
        {
            return Err(Self::prefix_changed_compaction_error());
        }
        let tokens_before = self.chat_state_handle.get_total_tokens().await;
        let trigger_str = if auto_trigger { "auto" } else { "manual" };
        pin.trigger = trigger_str;
        let mut binding = pin.turn.binding.clone();
        #[cfg(test)]
        binding_tests::after_capture(self, &binding).await;
        let sampling_config = &binding.config;
        let context_window = sampling_config.context_window.get();
        {
            let span = tracing::Span::current();
            let trigger_pct = if context_window == 0 {
                0
            } else {
                ((tokens_before as f64 / context_window as f64) * 100.0).round() as i64
            };
            span.record("compaction_trigger_pct", trigger_pct);
            span.record(
                "compaction_threshold_pct",
                self.compaction.threshold_percent.get() as i64,
            );
            span.record("compaction_trigger", trigger_str);
        }
        let model_id = sampling_config.model.clone();
        let compaction = xai_grok_telemetry::events::CompactionScope::begin(
            xai_grok_telemetry::events::CompactionBeginParams {
                trigger,
                tokens_used: tokens_before,
                context_window,
                model_id: model_id.clone(),
                compaction_mode: match self.compaction.compaction_mode {
                    xai_chat_state::CompactionMode::Summary => {
                        xai_grok_telemetry::events::CompactionModeLabel::Summary
                    }
                    xai_chat_state::CompactionMode::Transcript => {
                        xai_grok_telemetry::events::CompactionModeLabel::Transcript
                    }
                    xai_chat_state::CompactionMode::Segments(_) => {
                        xai_grok_telemetry::events::CompactionModeLabel::Segments
                    }
                },
                two_pass_enabled: self.two_pass_active(),
                is_subagent: self.startup_hints.is_subagent,
            },
        );
        let user_context = self.goal_compaction_user_context();
        let compact_source = trigger_str;
        let gate = self.dispatch_pre_compact_gate(compact_source).await;
        if let xai_grok_hooks::result::PromptDecision::Block { hook_name, reason } = gate.decision {
            use xai_grok_session_kernel::compaction::Trigger;
            let source = match trigger {
                xai_grok_telemetry::events::CompactionTrigger::Manual => Trigger::Manual,
                xai_grok_telemetry::events::CompactionTrigger::Auto => Trigger::Auto,
            };
            if !source.pre_compact(true) {
                return Err(acp::Error::invalid_request().data(format!(
                    "{COMPACTION_FAILED_GUARD_PREFIX}blocked by PreCompact hook `{hook_name}`: {reason}"
                )));
            }
            tracing::info!(%hook_name, "Ignoring PreCompact block for automatic compaction");
        }
        #[cfg(test)]
        if let Some(hook) = AFTER_HISTORY_READ.with(|slot| slot.borrow_mut().take()) {
            hook().await;
        }

        pin.check(self).await?;
        let assembly_start = std::time::Instant::now();
        let shaken = pin.shake(self).await?;
        if shaken
            && auto_trigger
            && !self
                .compaction
                .prefire
                .claim(pin.turn.head, pin.stop.generation())
        {
            return Err(Self::prefix_changed_compaction_error());
        }
        let tool_surface = self.prepare_compaction_tool_surface(&binding).await?;
        pin.check(self).await?;
        let compaction_tool_tokens =
            xai_chat_state::estimate_tool_specs_tokens(&tool_surface.tools);
        let tokens_after = xai_chat_state::estimate_conversation_tokens(&pin.items)
            .saturating_add(compaction_tool_tokens);
        #[cfg(test)]
        let sampling_config = self.reconstruct_full_config_from_binding(&binding).await;
        #[cfg(test)]
        binding_tests::record_reconstruction(&sampling_config);
        let sampling_client = self
            .prepare_chat_completion_from_binding(&mut binding, false)
            .await?;
        let below_target = |tokens| {
            tokens < context_window
                && !xai_token_estimation::exceeds_threshold(
                    tokens,
                    context_window,
                    self.compaction.threshold_percent.get(),
                )
        };
        if auto_trigger
            && shaken
            && below_target(tokens_after)
            && below_target(self.chat_state_handle.get_estimated_total_tokens().await)
            && self
                .check_compacted_prefix(
                    &pin.items,
                    &binding.config,
                    &tool_surface,
                    Some(&sampling_client),
                )
                .is_ok()
        {
            pin.check(self).await?;
            compaction.complete(
                xai_grok_telemetry::events::CompactionCompleteStats {
                    tokens_after,
                    two_pass_used: false,
                    segments_queued: 0,
                    degenerate_retries: 0,
                    input_overflow_retries: 0,
                },
                xai_grok_telemetry::events::CompactionTiming {
                    model_wait_ms: None,
                    pre_compaction_ms: Some(assembly_start.elapsed().as_millis() as u64),
                    post_compaction_ms: None,
                },
            );
            return Ok(());
        }
        pin.check(self).await?;
        let summary_count = self
            .compaction
            .count
            .load(std::sync::atomic::Ordering::Relaxed)
            .checked_add(1)
            .ok_or_else(Self::unacked_compaction_error)?;
        let flush_snapshot = self
            .memory_before_compaction(tokens_before, context_window, summary_count)
            .await;
        pin.check(self).await?;
        let full_conversation = &pin.items;
        let codex_provider_conversation = full_conversation;
        let conv_len = full_conversation.len();
        let system_message = full_conversation
            .iter()
            .find(|item| matches!(item, ConversationItem::System(_)))
            .cloned();
        let history_len = full_conversation.len();
        let system_message = match system_message {
            Some(msg) => msg,
            None => {
                tracing::error!(
                    session_id = %self.session_info.id.0,
                    conversation_len = conv_len,
                    "Compaction failed: no system message in conversation history"
                );
                return Err(acp::Error::internal_error().data(format!(
                    "{COMPACTION_FAILED_GUARD_PREFIX}no system message in conversation history"
                )));
            }
        };
        let segment_messages = if self.compaction.compaction_mode.writes_segments() {
            xai_chat_state::compaction_utils::prepare_conversation_for_segment(
                full_conversation.clone(),
            )
        } else {
            Vec::new()
        };

        let pre_compaction_ms = assembly_start.elapsed().as_millis() as u64;
        #[cfg(test)]
        let compaction_token_input = serde_json::to_value(&tool_surface.tools).unwrap();
        #[cfg(test)]
        let compaction_tools = tool_surface.tools.clone();
        #[cfg(test)]
        binding_tests::record_inputs(binding_tests::GeneratorInputs {
            site: "full",
            history: pin.items.clone(),
            tools: compaction_tools.clone(),
            hosted: tool_surface.hosted_tools.clone(),
            token_kind: "specs",
            token_input: compaction_token_input,
            tool_tokens: compaction_tool_tokens,
            config: sampling_config.clone(),
            client_backend: sampling_client.api_backend(),
            idle_timeout: self.inference_idle_timeout,
            wall_clock_budget_secs: self
                .agent
                .borrow()
                .compaction_policy()
                .wall_clock_budget_secs,
            tool_choice: self.compaction.tool_choice,
        });

        let use_short_prompt = false;
        let mut passes = passes::Passes {
            actor: self,
            pin: &pin,
            client: pin.guard_client(self.chat_state_handle.clone(), sampling_client),
            tools: tool_surface,
            tool_tokens: compaction_tool_tokens,
            prompt: build_compaction_prompt(user_context.as_deref(), use_short_prompt),
            attempts: 0,
            overflows: 0,
            lossy: lossy_input,
        };
        let summary = match Box::pin(passes.summarize()).await {
            Ok(summary) => summary,
            Err(error) => {
                if cancel.is_cancelled() || matches!(error, CompactFailure::Cancelled) {
                    return self.emit_compact_cancelled(auto_trigger).await;
                }
                pin.check(self).await?;
                let suppress = matches!(
                    error,
                    CompactFailure::Deterministic(_)
                        | CompactFailure::ModelBound(_)
                        | CompactFailure::Overflow(_)
                );
                let err = error.into_acp_error();
                if auto_trigger && suppress {
                    let detail = crate::sampling::error::acp_error_message(&err);
                    self.suppress_auto_compaction(
                        Self::classify_suppress_reason(&detail),
                        &detail,
                        tokens_before,
                        context_window,
                    )
                    .await;
                }
                return Err(err);
            }
        };
        let two_pass_used = summary.recent.is_some();
        let compact_output = summary.output;
        let generate_session_compact = compact_output.content.clone();
        let user_message_prefix = self.build_user_message_prefix().await;
        let conversation = codex_provider_conversation;
        let (discovered_agents_md, all_skills_for_compaction, _edited_paths, mut state_context) =
            if use_short_prompt {
                let empty_edited: std::collections::BTreeSet<String> = Default::default();
                let ctx = CompactionStateContext::build(
                    conversation,
                    CompactionInputs {
                        goal_objective: self.goal_objective_for_compaction(),
                        ..Default::default()
                    },
                )
                .await;
                (Vec::<std::path::PathBuf>::new(), vec![], empty_edited, ctx)
            } else {
                let agents_md: Vec<std::path::PathBuf> = self
                    .agent
                    .borrow()
                    .tool_bridge()
                    .agents_md_reminded_paths()
                    .await
                    .into_iter()
                    .collect();
                let skills = self.slash_skills_for_resolve().await;
                let edited_paths = self.chat_state_handle.get_agent_edited_paths().await;
                let ctx = {
                    let bridge_tasks = self
                        .agent
                        .borrow()
                        .tool_bridge()
                        .list_background_tasks()
                        .await;
                    let pending_tasks: Vec<_> =
                        bridge_tasks.into_iter().filter(|t| !t.completed).collect();
                    let (execute_tool_name, monitor_tool_name) = if pending_tasks.is_empty() {
                        (None, None)
                    } else {
                        let agent_ref = self.agent.borrow();
                        let bridge = agent_ref.tool_bridge();
                        let empty = serde_json::json!({});
                        let execute = bridge
                            .render_prompt("${{ tools.by_kind.execute }}", &empty)
                            .await
                            .filter(|s| !s.is_empty() && !s.contains("by_kind"));
                        let monitor = bridge
                            .render_prompt("${{ tools.by_kind.monitor }}", &empty)
                            .await
                            .filter(|s| !s.is_empty() && !s.contains("by_kind"));
                        (execute, monitor)
                    };
                    let running_tasks: Vec<_> = pending_tasks
                        .into_iter()
                        .map(|t| {
                            let tool_name = match t.kind {
                                xai_grok_tools::computer::types::TaskKind::Monitor => {
                                    monitor_tool_name.clone()
                                }
                                xai_grok_tools::computer::types::TaskKind::Bash => {
                                    execute_tool_name.clone()
                                }
                            };
                            CompactionStateContext::task_summary(
                                t.task_id, t.command, "running", tool_name,
                            )
                        })
                        .collect();
                    let running_subagents = if let Some(ref event_tx) =
                        self.tool_context.subagent_event_tx
                    {
                        let (tx, rx) = tokio::sync::oneshot::channel();
                        use xai_grok_tools::implementations::grok_build::task::types::{
                            SubagentEvent, SubagentListActiveRequest,
                        };
                        let _ =
                            event_tx.send(SubagentEvent::ListActive(SubagentListActiveRequest {
                                parent_session_id: self.session_id_string(),
                                respond_to: tx,
                            }));
                        rx.await
                        .unwrap_or_default()
                        .into_iter()
                        .map(|s| crate::session::helpers::compaction_context::RunningSubagentSummary {
                            subagent_id: s.subagent_id,
                            subagent_type: s.subagent_type,
                            description: s.description,
                            elapsed_ms: s.elapsed_ms,
                        })
                        .collect()
                    } else {
                        vec![]
                    };
                    let connected_mcp_servers = {
                        use crate::session::helpers::compaction_context::CompactionServerSummary;
                        use xai_grok_tools::implementations::search_tool::{
                            sanitize_description, truncate_description,
                        };
                        self.connected_server_summaries()
                            .into_iter()
                            .map(|s| {
                                let desc = s
                                    .description
                                    .map(|d| truncate_description(&sanitize_description(&d)))
                                    .filter(|d| !d.is_empty());
                                CompactionServerSummary {
                                    name: s.name,
                                    tool_count: s.tool_count,
                                    description: desc,
                                }
                            })
                            .collect()
                    };
                    let todos = {
                        use crate::session::helpers::compaction_context::{
                            TodoSummary, TodoSummaryStatus,
                        };
                        use crate::tools::todo::{TodoState, TodoStatus};
                        use xai_grok_tools::types::resources::State;
                        let bridge = self.agent.borrow().tool_bridge().clone();
                        bridge
                            .read_resource::<State<TodoState>>()
                            .await
                            .map(|s| {
                                s.0.todo_items_with_ids()
                                    .map(|(id, item)| TodoSummary {
                                        id: id.clone(),
                                        content: item.content.clone(),
                                        status: match item.status {
                                            TodoStatus::Pending => TodoSummaryStatus::Pending,
                                            TodoStatus::InProgress => TodoSummaryStatus::InProgress,
                                            TodoStatus::Completed => TodoSummaryStatus::Completed,
                                            TodoStatus::Cancelled => TodoSummaryStatus::Cancelled,
                                        },
                                    })
                                    .collect()
                            })
                            .unwrap_or_default()
                    };
                    let scheduled_loops = {
                        use crate::session::helpers::compaction_context::ScheduledLoopSummary;
                        let now = chrono::Utc::now();
                        let bridge = self.agent.borrow().tool_bridge().clone();
                        bridge
                        .list_scheduled_tasks()
                        .await
                        .into_iter()
                        .filter(|t| t.pending_fire_at(now).is_some())
                        .map(|t| {
                            let next_fire_at = format_loop_next_fire(
                                t.next_fire_at(),
                                now,
                            );
                            ScheduledLoopSummary {
                                task_id: t.id,
                                interval: xai_grok_tools::implementations::grok_build::scheduler::interval::interval_to_human(
                                    t.interval_secs,
                                ),
                                next_fire_at,
                                prompt: t.prompt,
                                recurring: t.recurring,
                                durable: t.durable,
                            }
                        })
                        .collect()
                    };
                    let workflows = {
                        use crate::session::helpers::compaction_context::WorkflowRunSummary;
                        let tracker = self.workflow_tracker().await;
                        let guard = tracker.lock();
                        guard
                            .list()
                            .into_iter()
                            .filter(|r| !r.status.is_terminal())
                            .map(|r| WorkflowRunSummary {
                                elapsed_ms: guard.elapsed_ms(&r.run_id),
                                name: r.name,
                                run_id: r.run_id,
                                status: r.status.as_ref().to_string(),
                                objective: r.objective,
                                current_phase: r.current_phase,
                                agents_used: r.agents_used,
                                agent_budget: r.agent_budget,
                            })
                            .collect::<Vec<_>>()
                    };
                    let workflow_tool_name = if workflows.is_empty() {
                        None
                    } else {
                        use xai_grok_tools::types::tool::ToolKind;
                        self.agent
                            .borrow()
                            .tool_bridge()
                            .tool_for_kind(ToolKind::Workflow)
                            .await
                            .filter(|s| !s.is_empty())
                    };
                    CompactionStateContext::build(
                        conversation,
                        CompactionInputs {
                            running_tasks,
                            running_subagents,
                            agent_edited_paths: edited_paths.clone(),
                            connected_mcp_servers,
                            todos,
                            scheduled_loops,
                            workflows,
                            workflow_tool_name,
                            goal_objective: self.goal_objective_for_compaction(),
                            ..Default::default()
                        },
                    )
                    .await
                };
                (agents_md, skills, edited_paths, ctx)
            };
        if self.is_cursor_harness() {
            state_context.images = CompactionImageContext::default();
        }
        let harvested_paths = std::mem::take(&mut state_context.images.attached_paths);
        let (kept, dropped_paths) = if harvested_paths.is_empty() {
            (Vec::new(), 0)
        } else {
            match crate::session::persistence::ensure_owner_only_session_dir(&self.session_info) {
                Ok(session_dir) => {
                    retain_session_asset_files(
                        harvested_paths,
                        &crate::session::image_describe::session_assets_dir(&session_dir),
                    )
                    .await
                }
                Err(error) => {
                    tracing::warn!(
                        ?error,
                        "compaction: session dir unavailable; attached image paths dropped"
                    );
                    (Vec::new(), harvested_paths.len())
                }
            }
        };
        state_context.images.attached_paths = kept;
        if dropped_paths > 0 {
            tracing::debug!(
                session_id = %self.session_info.id.0,
                dropped_paths,
                "compaction: dropped attached image paths that are not session asset files"
            );
        }
        use crate::session::helpers::compaction_context::SubagentToolNames;
        let subagent_tool_names: Option<SubagentToolNames> =
            if use_short_prompt || state_context.running_subagents.is_empty() {
                None
            } else {
                let agent_ref = self.agent.borrow();
                let bridge = agent_ref.tool_bridge();
                let empty = serde_json::json!({});
                let poll_name = bridge
                    .render_prompt("${{ tools.by_kind.background_task_action }}", &empty)
                    .await
                    .filter(|s| !s.is_empty() && !s.contains("by_kind"));
                let cancel_name = bridge
                    .render_prompt("${{ tools.by_kind.kill_task_action }}", &empty)
                    .await
                    .filter(|s| !s.is_empty() && !s.contains("by_kind"));
                match (poll_name, cancel_name) {
                    (Some(poll), Some(cancel)) => Some(SubagentToolNames { poll, cancel }),
                    (poll, cancel) => {
                        tracing::warn!(
                            session_id = %self.session_info.id.0,
                            poll_resolved = poll.is_some(),
                            cancel_resolved = cancel.is_some(),
                            "could not resolve subagent tool names, \
                             omitting subagent reminder from compacted conversation"
                        );
                        None
                    }
                }
            };
        use crate::session::helpers::compaction_context::McpToolNames;
        // The legacy hint has its own render site here, independent of the turn path's
        // `acp_session_impl/mcp.rs:722`, so the same predicate is applied here too: an admitted row
        // must not be told to call `search_tool` after a `/compress` it natively declares. Only the
        // sentence is gated — `helpers/compaction_context.rs:237` gates the server list separately,
        // and `:244` is this value's sole consumer.
        let mcp_tool_names: Option<McpToolNames> = if use_short_prompt
            || state_context.connected_mcp_servers.is_empty()
            || self
                .models_manager
                .model_supports_search_tool(self.current_model_id().await.as_str())
            || self.hosted_namespace_withholds_bridge().await
        {
            None
        } else {
            let agent_ref = self.agent.borrow();
            let bridge = agent_ref.tool_bridge();
            let empty = serde_json::json!({});
            let search_name = bridge
                .render_prompt("${{ tools.by_kind.search_tool }}", &empty)
                .await
                .filter(|s| !s.is_empty() && !s.contains("by_kind"));
            let call_name = bridge
                .render_prompt("${{ tools.by_kind.use_tool }}", &empty)
                .await
                .filter(|s| !s.is_empty() && !s.contains("by_kind"));
            match (search_name, call_name) {
                (Some(search), Some(call)) => Some(McpToolNames { search, call }),
                _ => None,
            }
        };
        let memory_backend_impl = {
            let g = self.memory.storage.borrow();
            g.as_ref()
                .zip(self.memory.backend_params.as_ref())
                .map(|(storage, params)| {
                    crate::session::memory::MemoryBackendImpl::from_session_params(
                        storage.clone(),
                        &crate::session::memory::MemoryBackendParams {
                            search_source:
                                crate::session::memory::MemorySearchSource::CompactionRecovery,
                            ..params.clone()
                        },
                    )
                })
        };
        let memory_opt_out = false;
        let memory_ref: Option<&dyn xai_grok_tools::types::memory_backend::MemoryBackend> =
            if memory_opt_out {
                None
            } else {
                memory_backend_impl
                    .as_ref()
                    .map(|b| b as &dyn xai_grok_tools::types::memory_backend::MemoryBackend)
            };
        let suppress_state_reminder = false;
        let workflow_listing = self.workflow_listing_for_prompt();
        let system_reminder = if suppress_state_reminder {
            workflow_listing.as_deref().map(|listing| {
                let tag = self.reminder_wrapper_tag();
                format!("<{tag}>\n## Available Workflows\n{listing}\n</{tag}>")
            })
        } else {
            to_system_reminder(
                &state_context,
                &discovered_agents_md,
                &all_skills_for_compaction,
                memory_ref,
                subagent_tool_names.as_ref(),
                mcp_tool_names.as_ref(),
                workflow_listing.as_deref(),
            )
            .await
        };
        let system_reminder = {
            let plan_path = {
                let guard = self.plan_mode.lock();
                guard
                    .is_active()
                    .then(|| guard.plan_file_path().to_path_buf())
            };
            if let Some(plan_path) = plan_path {
                let plan_has_content =
                    crate::session::plan_mode::plan_file_has_content(&plan_path).await;
                let template = crate::session::plan_mode::plan_mode_reminder_full_template();
                let wrapper = self.reminder_wrapper_tag();
                let rendered = self
                    .render_plan_template(template, &plan_path, plan_has_content)
                    .await;
                match (system_reminder, rendered) {
                    (Some(mut existing), Some(plan_section)) => {
                        if let Some(pos) = existing.rfind("</system-reminder>") {
                            existing.insert_str(pos, &format!("\n\n{}\n", plan_section));
                        } else {
                            existing.push_str("\n\n");
                            existing.push_str(&plan_section);
                        }
                        Some(existing)
                    }
                    (None, Some(plan_section)) => Some(format!(
                        "<{tag}>\n{body}\n</{tag}>",
                        tag = wrapper,
                        body = plan_section,
                    )),
                    (existing, None) => {
                        tracing::warn!(
                            session_id = %self.session_info.id.0,
                            "compaction: plan mode active but template render failed"
                        );
                        existing
                    }
                }
            } else {
                system_reminder
            }
        };
        let system_reminder = if let Some(goal_section) = self.compaction_goal_section().await {
            use crate::session::acp_session::splice_goal_section;
            match system_reminder {
                Some(existing) => Some(splice_goal_section(&existing, &goal_section)),
                None => {
                    let tag = self.reminder_wrapper_tag();
                    Some(format!("<{tag}>\n{goal_section}\n</{tag}>"))
                }
            }
        } else {
            system_reminder
        };
        let agents_md_reminder = self.agent.borrow().agents_md_user_reminder();
        let compaction_context = state_context.for_compaction();
        let compaction_state_context: &CompactionStateContext = &compaction_context;
        tracing::debug!(
            session_id = %self.session_info.id.0,
            has_last_user_query = compaction_state_context.last_user_query.is_some(),
            last_turn_image_parts = compaction_state_context.images.last_turn_image_parts.len(),
            has_last_turn_image_files = compaction_state_context
                .images
                .last_turn_image_files
                .is_some(),
            "compaction: last-turn image context"
        );
        let transcript_hint = self.transcript_hint().await;
        let apply_start = std::time::Instant::now();
        let raw_compacted = build_compacted_history(CompactedHistoryInput {
            system_message: system_message.clone(),
            user_message_prefix: user_message_prefix.clone(),
            agents_md_reminder: agents_md_reminder.clone(),
            state_context: compaction_state_context,
            compaction_summary: generate_session_compact.clone(),
            system_reminder: system_reminder.clone(),
            summary_before_recent: use_short_prompt,
            transcript_hint: transcript_hint.clone(),
            summary_count,
        });
        let sanitize_result = sanitize_compacted_history(raw_compacted);
        let compacted_history = if sanitize_result.stripped_tool_call_ids.is_empty() {
            sanitize_result.items
        } else {
            tracing::warn!(
                session_id = %self.session_info.id,
                stripped_count = sanitize_result.stripped_tool_call_ids.len(),
                stripped_ids = ?sanitize_result.stripped_tool_call_ids,
                "compaction: stripped orphaned ToolResults from compacted history"
            );
            sanitize_result.items
        };
        let remaining_violations = validate_compacted_history(&compacted_history);
        let mut compacted_history = if remaining_violations.is_empty() {
            compacted_history
        } else {
            tracing::error!(
                session_id = %self.session_info.id,
                violation_count = remaining_violations.len(),
                violation_ids = ?remaining_violations,
                "compaction: sanitized history still has invalid ToolResults -- \
                 falling back to minimal compacted history (no recent_messages)"
            );
            build_compacted_history(CompactedHistoryInput {
                system_message,
                user_message_prefix,
                agents_md_reminder,
                state_context: &state_context.for_compaction(),
                compaction_summary: generate_session_compact.clone(),
                system_reminder,
                summary_before_recent: use_short_prompt,
                transcript_hint,
                summary_count,
            })
        };

        let native = summary.native.is_some();
        let canonical = if native {
            format!("Summary:\n{}", compact_output.content)
        } else {
            generate_session_compact.clone()
        };
        if let Some(row) = summary.native {
            let system_len = pin
                .items
                .iter()
                .take_while(|item| matches!(item, ConversationItem::System(_)))
                .count();
            let (system, rest) = pin.items.split_at(system_len);
            let mut replacement =
                xai_chat_state::compaction_utils::build_codex_remote_compaction_v2_history(
                    rest, row,
                );
            xai_grok_sampling_types::HistoryProjector::seal_remote_branch(
                &mut replacement,
                pin.branch.ids.clone(),
                pin.branch.pairs.clone(),
                canonical.clone(),
            )
            .map_err(|_| Self::unacked_compaction_error())?;
            compacted_history = system.to_vec();
            compacted_history.extend(replacement);
        }
        // kp-disc (formal hybrid): never drop live pending Discovery groups
        // (AwaitResults / ContinueOriginal) during compaction.
        self.retain_live_pending_discovery_items(&mut compacted_history, history_len)
            .await;
        // apex-ayl.89 (C1-lite, Site A): validate the final-form
        // projection of the candidate history BEFORE any persistence or
        // replace — an over-cap install bricks every subsequent turn with
        // a local pre-HTTP rejection. Fail loud; nothing is persisted,
        // nothing replaced.
        if let Err(e) = self.check_compacted_prefix(
            &compacted_history,
            &binding.config,
            &passes.tools,
            Some(&passes.client),
        ) {
            return Err(self.reject_over_cap_install(&e, auto_trigger).await);
        }
        let post_compaction_ms = apply_start.elapsed().as_millis() as u64;
        if cancel.is_cancelled() {
            return self.emit_compact_cancelled(auto_trigger).await;
        }
        let prefix_len = if self
            .compaction
            .prefix_released
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            0
        } else {
            self.startup_hints.inherited_prefix_len.unwrap_or(0)
        };
        let (mut compacted_history, release_prefix) = if prefix_len == 0 {
            (compacted_history, false)
        } else {
            self.resolve_forked_compacted_history(
                codex_provider_conversation,
                compacted_history,
                prefix_len,
                tokens_before,
                context_window,
            )
        };
        if self.memory.mode() == Some(crate::config::MemoryMode::V2) {
            if self.memory.can_expose_v2() {
                crate::session::helpers::memory_context::preserve_compacted_memory(
                    codex_provider_conversation,
                    &mut compacted_history,
                );
            } else {
                xai_chat_state::conversation_util::remove_memory_context(&mut compacted_history);
            }
        }
        if let Err(e) = self.check_compacted_prefix(
            &compacted_history,
            &binding.config,
            &passes.tools,
            Some(&passes.client),
        ) {
            return Err(self.reject_over_cap_install(&e, auto_trigger).await);
        }

        pin.install(
            self,
            compacted_history,
            summary.source,
            canonical,
            summary.recent,
            native,
        )
        .await?;
        self.compaction
            .count
            .fetch_max(summary_count, std::sync::atomic::Ordering::Relaxed);
        if let Some(snapshot) = flush_snapshot {
            self.flush_after_receipt(
                snapshot,
                summary_count,
                if auto_trigger {
                    "pre_compact_on_error"
                } else {
                    "pre_compaction"
                },
            );
        }
        if let Some(ref recovery_backend) = memory_backend_impl {
            let n = recovery_backend
                .search_counter
                .load(std::sync::atomic::Ordering::Relaxed);
            if n > 0 {
                self.memory
                    .compaction_recovery_count
                    .fetch_add(n, std::sync::atomic::Ordering::Relaxed);
                tracing::debug!(
                    target: xai_grok_telemetry::memory_log::TARGET,
                    count = n,
                    "MEMORY_COMPACTION_RECOVERY: {} search(es) performed",
                    n,
                );
            }
        }
        self.signals_handle().record_compaction(tokens_before);
        if let Some(usage) = summary.usage {
            self.chat_state_handle.record_model_call_usage(
                Some(model_id.clone()),
                usage.clone(),
                compact_output.model_wait_ms(),
                None,
            );
            self.signals_handle()
                .record_token_usage(usage.completion_tokens, usage.reasoning_tokens);
        }
        let segments_queued = u32::from(
            self.persist_compaction_segment(&segment_messages, &generate_session_compact),
        );
        if release_prefix {
            self.compaction
                .prefix_released
                .store(true, std::sync::atomic::Ordering::Relaxed);
            tracing::Span::current().record("compaction_prefix_released", true);
        }
        self.reseed_active_goal_after_compaction().await;
        let new_len = self.chat_state_handle.get_conversation_len().await;
        if self.startup_hints.inherited_prefix_len.is_some() {
            let post_replace_tokens = self.chat_state_handle.get_total_tokens().await;
            if xai_token_estimation::exceeds_threshold(
                post_replace_tokens,
                context_window,
                self.compaction.threshold_percent.get(),
            ) {
                self.compaction
                    .auto_compact_suppressed
                    .store(SUPPRESS_STICKY, std::sync::atomic::Ordering::Relaxed);
                tracing::warn!(
                    session_id = %self.session_info.id.0,
                    post_replace_tokens,
                    context_window,
                    "compaction: released history still over threshold; suppressing AUTO to avoid a re-loop"
                );
            } else {
                self.compaction
                    .auto_compact_suppressed
                    .store(SUPPRESS_NONE, std::sync::atomic::Ordering::Relaxed);
            }
        } else {
            self.compaction
                .auto_compact_suppressed
                .store(SUPPRESS_NONE, std::sync::atomic::Ordering::Relaxed);
        }
        self.last_idle_flush_conversation_len
            .store(new_len, std::sync::atomic::Ordering::Relaxed);
        self.memory
            .context_injected
            .store(false, std::sync::atomic::Ordering::Relaxed);
        if self.memory.is_enabled() {
            tracing::info!(target: xai_grok_telemetry::memory_log::TARGET, "MEMORY_COMPACT: post-compaction reset, next turn re-checks injection (search only if no block persisted)");
        }
        let _ = self
            .notifications
            .persistence_tx
            .send(PersistenceMsg::PlanState(
                crate::tools::todo::TodoState::default(),
            ));
        self.agent
            .borrow()
            .tool_bridge()
            .on_agents_md_compaction()
            .await;
        self.agent
            .borrow()
            .tool_bridge()
            .on_skill_discovery_compaction()
            .await;
        self.rearm_failed_server_announcements().await;
        if self
            .tool_bridge_handle()
            .toolset()
            .tool_name_for_kind(xai_grok_tools::types::tool::ToolKind::UseTool)
            .is_some()
            && !self.hosted_namespace_withholds_bridge().await
            && let Some(hint) = self.rendered_mcp_hint().await
        {
            self.push_system_reminder_with_tag(&hint, self.reminder_wrapper_tag());
        }
        self.plan_mode.lock().reset_after_compaction();
        self.persist_plan_mode_state();
        self.dispatch_hook(
            xai_grok_hooks::event::HookEventName::PostCompact,
            xai_grok_hooks::event::HookPayload::PostCompact {
                source: compact_source.into(),
            },
            None,
        )
        .await;
        let tokens_after = self.chat_state_handle.get_total_tokens().await;
        {
            let span = tracing::Span::current();
            span.record("compaction_tokens_after", tokens_after as i64);
            span.record(
                "compaction_summary_chars",
                compact_output.content.chars().count() as i64,
            );

            span.record("compaction_attempts", passes.attempts as i64);
            span.record(
                "compaction_input_overflow_rejections",
                passes.overflows as i64,
            );
            let stop_reason = compact_output.stop_reason.as_deref().unwrap_or("stop");
            span.record("compaction_stop_reason", stop_reason);
            let outcome = if compact_output.truncated {
                CompactionOutcome::Truncated
            } else {
                CompactionOutcome::Success
            };
            span.record("compaction_outcome", outcome.as_ref());
            span.record("compaction_delta_count", compact_output.delta_count as i64);
            if let Some(ms) = compact_output.ttft_ms {
                span.record("compaction_ttft_ms", ms as i64);
            }
            if let Some(ms) = compact_output.stream_ms {
                span.record("compaction_stream_ms", ms as i64);
            }
            if let Some(ms) = compact_output.itl_max_ms {
                span.record("compaction_itl_max_ms", ms as i64);
            }
        }
        compaction.complete(
            xai_grok_telemetry::events::CompactionCompleteStats {
                tokens_after,
                two_pass_used,
                segments_queued,
                degenerate_retries: 0,
                input_overflow_retries: passes.overflows,
            },
            xai_grok_telemetry::events::CompactionTiming {
                model_wait_ms: compact_output.model_wait_ms(),
                pre_compaction_ms: Some(pre_compaction_ms),
                post_compaction_ms: Some(post_compaction_ms),
            },
        );
        Ok(())
    }
    pub(crate) fn should_auto_compact(
        &self,
        total_tokens: u64,
        context_window: std::num::NonZeroU64,
    ) -> Option<AutoCompactTriggerInfo> {
        let cw = context_window.get();
        if xai_token_estimation::exceeds_threshold(
            total_tokens,
            cw,
            self.compaction.threshold_percent.get(),
        ) {
            let percentage = xai_token_estimation::usage_percentage_u8(total_tokens, cw);
            Some(AutoCompactTriggerInfo {
                tokens_used: total_tokens,
                context_window: cw,
                percentage,
                reason_override: None,
            })
        } else {
            None
        }
    }
    /// Returns true if the error response indicates tokens exceed the model's context window.
    /// Inspects only the model-metadata portion of the [`SamplingErrorInfo`] (the `context_window` field) against the tracked token estimate.
    /// Called from `handle_sampling_failure` with the `SamplingErrorInfo` the sampler hands back.
    pub(crate) async fn should_compact_on_error(
        &self,
        err: &xai_grok_sampler::SamplingErrorInfo,
    ) -> bool {
        if self.compaction.is_suppressed() {
            return false;
        }
        self.estimate_exceeds_error_context_window(err).await
    }
    /// The request's token estimate exceeds the failed response's reported context window.
    /// This probable-overflow signal is shared by compact-and-resubmit and the mid-salvage truncated-complete arm.
    /// The latter must see overflows even while compaction is suppressed.
    pub(crate) async fn estimate_exceeds_error_context_window(
        &self,
        err: &xai_grok_sampler::SamplingErrorInfo,
    ) -> bool {
        let Some(ref metadata) = err.model_metadata else {
            return false;
        };
        let Some(context_window) = metadata.context_window else {
            return false;
        };
        if context_window == 0 {
            return false;
        }
        let estimated_total = self.chat_state_handle.get_estimated_total_tokens().await;
        estimated_total > context_window
    }
    /// Pre-sampling compaction check.
    /// Uses `get_estimated_total_tokens()` (exact prior count plus a byte-estimate of items since last response) so tool results are accounted for.
    /// Returns `None` when `is_flushing`.
    pub(crate) async fn check_auto_compact_needed(&self) -> Option<AutoCompactTriggerInfo> {
        if self
            .memory
            .is_flushing
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            return None;
        }
        let sampling_cfg = self.chat_state_handle.get_sampling_config().await;
        let context_window = sampling_cfg.as_ref().map(|c| c.context_window)?;
        let cw = context_window.get();
        let model = sampling_cfg
            .as_ref()
            .map(|c| c.model.clone())
            .unwrap_or_default();
        let estimated_total = self.chat_state_handle.get_estimated_total_tokens().await;
        self.signals_handle()
            .update_context_usage(estimated_total, cw);
        if self.compaction.is_suppressed() {
            return None;
        }
        if self
            .compaction
            .force_compact
            .compare_exchange(
                true,
                false,
                std::sync::atomic::Ordering::Relaxed,
                std::sync::atomic::Ordering::Relaxed,
            )
            .is_ok()
        {
            let percentage = xai_token_estimation::usage_percentage_u8(estimated_total, cw);
            tracing::info!(
                "Forced auto-compact trigger (debug): model={model}, \
                 {percentage}% full ({estimated_total}/{cw} tokens)",
            );
            return Some(AutoCompactTriggerInfo {
                tokens_used: estimated_total,
                context_window: cw,
                percentage,
                reason_override: None,
            });
        }
        if let Some(trigger_info) = self.should_auto_compact(estimated_total, context_window) {
            tracing::info!(
                "Pre-sampling auto-compact trigger: model={model}, \
                 {}% full ({}/{} tokens)",
                trigger_info.percentage,
                trigger_info.tokens_used,
                trigger_info.context_window,
            );
            return Some(trigger_info);
        }
        None
    }
    /// Returns `Some` when tool call outputs have pushed the estimated token count past the context window, so pre-emptive compaction is needed.
    pub(crate) async fn check_preflight_overflow(&self) -> Option<AutoCompactTriggerInfo> {
        if self.compaction.is_suppressed() {
            return None;
        }
        let estimated_total = self.chat_state_handle.get_estimated_total_tokens().await;
        let cfg = self.chat_state_handle.get_sampling_config().await?;
        let cw = cfg.context_window.get();
        if estimated_total <= cw {
            return None;
        }
        let overflow = estimated_total.saturating_sub(cw);
        let percentage = xai_token_estimation::usage_percentage_u8(estimated_total, cw);
        tracing::warn!(
            estimated_total,
            context_window = cw,
            overflow,
            model = %cfg.model,
            "CONTEXT_OVERFLOW_PREFLIGHT: estimated tokens exceed context window \
             after tool call outputs"
        );
        Some(AutoCompactTriggerInfo {
            tokens_used: estimated_total,
            context_window: cw,
            percentage,
            reason_override: None,
        })
    }
    /// On model change: clear sticky/other suppress and compact if the window shrank.
    /// Leaves credit/auth suppress (a switch can't fix those) and short-circuits.
    /// Auth compact failures abort the turn (same as pre-sampling/preflight).
    pub(crate) async fn maybe_compact_on_model_switch(self: &Arc<Self>) -> Result<(), acp::Error> {
        self.refresh_token_if_expired().await;
        let Some(prev) = self.compaction.previous_model.take() else {
            return Ok(());
        };
        let Some(cfg) = self.chat_state_handle.get_sampling_config().await else {
            return Ok(());
        };
        if cfg.model == prev.model_slug {
            return Ok(());
        }
        if self.is_account_state_suppressed() {
            return Ok(());
        }
        self.compaction
            .auto_compact_suppressed
            .store(SUPPRESS_NONE, std::sync::atomic::Ordering::Relaxed);
        if prev.context_window <= cfg.context_window.get() {
            return Ok(());
        }
        let total_tokens = self.chat_state_handle.get_estimated_total_tokens().await;
        let Some(trigger_info) = self.should_auto_compact(total_tokens, cfg.context_window) else {
            return Ok(());
        };
        tracing::info!(
            "Proactive model-switch compact: {} ({}) -> {} ({}), {}% full",
            prev.model_slug,
            prev.context_window,
            cfg.model,
            cfg.context_window.get(),
            trigger_info.percentage,
        );
        if let Err(e) = self.run_compact_only(trigger_info, false).await {
            tracing::error!(error = %e, "Model-switch compaction failed");
            if Self::is_auth_compact_error(&e) {
                return Err(self.surface_compact_auth_failure(e).await);
            }
        }
        Ok(())
    }
    /// Record the current model for model-switch detection on the next turn.
    pub(crate) async fn record_turn_model(&self) {
        if let Some(cfg) = self.chat_state_handle.get_sampling_config().await {
            self.compaction.previous_model.set(Some(
                crate::session::compaction_config::PreviousModelInfo {
                    model_slug: cfg.model.clone(),
                    context_window: cfg.context_window.get(),
                },
            ));
        }
    }

    /// Compact without auto-continue. The outer turn loop rebuilds and retries.
    /// Emits telemetry (`auto_compact_fired`) and UI notifications automatically.
    #[tracing::instrument(
        name = "session.compact",
        skip_all,
        fields(
            session_id = %self.session_info.id.0,
            trigger = "auto",
            mode = tracing::field::Empty,
            detail = tracing::field::Empty,
            pre_tokens = tracing::field::Empty,
            post_tokens = tracing::field::Empty,
            success = tracing::field::Empty,
            error = tracing::field::Empty,
        )
    )]
    async fn run_auto_pinned(
        self: &Arc<Self>,
        trigger_info: AutoCompactTriggerInfo,
        lossy_input: bool,

        pin: Option<CompactionPin>,
    ) -> Result<(), acp::Error> {
        use crate::extensions::notification::SessionUpdate as XaiSessionUpdate;

        let ticket = self.compaction.cancel.ticket();
        let _compaction_phase = self.turn_phases.begin_compaction();
        self.record_compaction_variant();
        let tokens_before = self.chat_state_handle.get_total_tokens().await;
        tracing::Span::current().record("pre_tokens", tokens_before as i64);
        xai_grok_telemetry::session_ctx::log_event(xai_grok_telemetry::events::AutoCompactFired {
            tokens_before: trigger_info.tokens_used,
            percentage: trigger_info.percentage,
        });
        let reason = if trigger_info.reason_override == Some(MODEL_FAMILY_SWITCH_COMPACT_BANNER) {
            MODEL_FAMILY_SWITCH_COMPACT_BANNER.to_string()
        } else {
            format!("Context window {}% full", trigger_info.percentage)
        };
        self.send_xai_notification(XaiSessionUpdate::AutoCompactStarted {
            tokens_used: trigger_info.tokens_used,
            context_window: trigger_info.context_window,
            percentage: trigger_info.percentage,
            reason,
        })
        .await;
        let compact_start = std::time::Instant::now();
        let result = self
            .run_compact_inner(
                pin,
                xai_grok_telemetry::events::CompactionTrigger::Auto,
                lossy_input,
            )
            .await;
        let elapsed_ms = compact_start.elapsed().as_millis() as i64;
        match result {
            Ok(()) => {
                let tokens_after = self.chat_state_handle.get_total_tokens().await;
                let span = tracing::Span::current();
                span.record("post_tokens", tokens_after as i64);
                span.record("success", true);
                self.send_xai_notification(XaiSessionUpdate::AutoCompactCompleted {
                    tokens_before: Some(trigger_info.tokens_used),
                    tokens_after,
                    elapsed_ms: Some(elapsed_ms),
                    summary_preview: None,
                })
                .await;
                self.emit_status_snapshot_detached();
                Ok(())
            }
            Err(e) => {
                let span = tracing::Span::current();
                span.record("success", false);
                span.record("error", e.to_string().as_str());
                let cancelled = !ticket.is_current()
                    || matches!(
                        crate::session::helpers::session_compact::compact_error_kind(&e),
                        Some(crate::session::helpers::session_compact::CompactErrorKind::Cancelled)
                    )
                    || e.data.as_ref().and_then(|d| d.as_str()).is_some_and(|s| {
                        s.contains(crate::session::helpers::session_compact::COMPACT_CANCELLED_MSG)
                    });
                if !cancelled && !self.compaction.is_suppressed() {
                    self.send_xai_notification(XaiSessionUpdate::AutoCompactFailed {
                        error: Self::failure_with_retry_guidance(
                            &crate::sampling::error::acp_error_message(&e),
                        ),
                    })
                    .await;
                }
                Err(e)
            }
        }
    }
}
#[cfg(test)]
#[path = "compaction_inline_auto_compact_flow_tests.rs"]
mod inline_auto_compact_flow_tests;

#[cfg(test)]
thread_local! {
    static REMOTE_V2_ATTEMPTS: std::cell::RefCell<Vec<xai_grok_sampling_types::ConversationRequest>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Capture the one remote attempt before final wire projection.
#[cfg(test)]
fn record_remote_v2_attempt(request: &xai_grok_sampling_types::ConversationRequest) {
    REMOTE_V2_ATTEMPTS.with(|slot| slot.borrow_mut().push(request.clone()));
}

#[cfg(test)]
pub(super) fn reset_remote_v2_attempts_for_test() {
    REMOTE_V2_ATTEMPTS.with(|slot| slot.borrow_mut().clear());
}

#[cfg(test)]
pub(super) fn take_remote_v2_attempts_for_test() -> Vec<xai_grok_sampling_types::ConversationRequest>
{
    REMOTE_V2_ATTEMPTS.with(|slot| std::mem::take(&mut *slot.borrow_mut()))
}

#[cfg(test)]
pub(super) fn record_compaction_refresh(site: &'static str, model: &str, base_url: &str) {
    binding_tests::record_refresh(site, model, base_url);
}

#[cfg(test)]
mod binding_tests {
    use super::super::{ModelAuthMemo, support};
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use xai_chat_state::RequestTransportBinding;
    use xai_grok_sampling_types::{HostedTool, ToolDefinition, ToolExposure, ToolSpec};
    use xai_grok_test_support::{MockInferenceServer, ScriptedResponse};

    pub(super) struct GeneratorInputs {
        pub site: &'static str,
        pub history: Vec<ConversationItem>,
        pub tools: Vec<ToolSpec>,
        pub hosted: Vec<HostedTool>,
        pub token_kind: &'static str,
        pub token_input: serde_json::Value,
        pub tool_tokens: u64,
        pub config: xai_grok_sampler::SamplerConfig,
        pub client_backend: ApiBackend,
        pub idle_timeout: std::time::Duration,
        pub wall_clock_budget_secs: u64,
        pub tool_choice: crate::util::config::CompactionToolChoice,
    }

    struct Trace {
        next: Option<RequestTransportBinding>,
        captured: Vec<RequestTransportBinding>,
        reconstruction: Option<xai_grok_sampler::SamplerConfig>,
        reconstruction_refreshes: usize,
        inputs: Option<GeneratorInputs>,
        before_send_refreshes: usize,
        remote_request: Option<ConversationRequest>,
        refreshes: Vec<(&'static str, String, String)>,
        refresh_count: Arc<AtomicUsize>,
    }

    thread_local! {
        static TRACE: std::cell::RefCell<Option<Trace>> = const { std::cell::RefCell::new(None) };
    }

    struct TraceGuard;

    impl TraceGuard {
        fn new(next: Option<RequestTransportBinding>, refresh_count: Arc<AtomicUsize>) -> Self {
            TRACE.with(|trace| {
                assert!(trace.borrow().is_none());
                *trace.borrow_mut() = Some(Trace {
                    next,
                    captured: Vec::new(),
                    reconstruction: None,
                    reconstruction_refreshes: 0,
                    inputs: None,
                    before_send_refreshes: 0,
                    remote_request: None,
                    refreshes: Vec::new(),
                    refresh_count,
                });
            });
            Self
        }

        fn take(&self) -> Trace {
            TRACE.with(|trace| trace.borrow_mut().take().unwrap())
        }
    }

    impl Drop for TraceGuard {
        fn drop(&mut self) {
            TRACE.with(|trace| *trace.borrow_mut() = None);
        }
    }

    pub(super) async fn after_capture(actor: &SessionActor, binding: &RequestTransportBinding) {
        let next = TRACE.with(|trace| {
            let mut trace = trace.borrow_mut();
            let trace = trace.as_mut()?;
            assert!(trace.captured.is_empty(), "one binding capture per sender");
            trace.captured.push(binding.clone());
            trace.next.take()
        });
        if let Some(next) = next {
            actor
                .chat_state_handle
                .install_transport_binding(next)
                .await
                .unwrap();
        }
    }

    pub(super) fn record_reconstruction(config: &xai_grok_sampler::SamplerConfig) {
        TRACE.with(|trace| {
            if let Some(trace) = trace.borrow_mut().as_mut() {
                assert!(trace.reconstruction.is_none());
                trace.reconstruction = Some(config.clone());
                trace.reconstruction_refreshes = trace.refresh_count.load(Ordering::SeqCst);
            }
        });
    }

    pub(super) fn record_inputs(inputs: GeneratorInputs) {
        TRACE.with(|trace| {
            if let Some(trace) = trace.borrow_mut().as_mut() {
                assert!(trace.inputs.is_none());
                trace.before_send_refreshes = trace.refresh_count.load(Ordering::SeqCst);
                trace.inputs = Some(inputs);
            }
        });
    }

    pub(super) fn record_remote_request(request: &ConversationRequest) {
        TRACE.with(|trace| {
            if let Some(trace) = trace.borrow_mut().as_mut() {
                assert!(trace.remote_request.is_none());
                trace.remote_request = Some(request.clone());
            }
        });
    }

    struct RefreshFailure(Arc<AtomicUsize>);

    #[async_trait::async_trait]
    impl xai_grok_login::refresh::TokenRefresher for RefreshFailure {
        async fn refresh(
            &self,
            reason: xai_grok_login::refresh::RefreshReason,
        ) -> xai_grok_login::refresh::RefreshOutcome {
            assert_eq!(reason, xai_grok_login::refresh::RefreshReason::PreRequest);
            self.0.fetch_add(1, Ordering::SeqCst);
            xai_grok_login::refresh::RefreshOutcome::TransientFailure {
                message: "u7 synthetic refresh unavailable".into(),
            }
        }
    }

    // Effective configuration caches its home, so isolate before the first lookup.
    fn isolated(name: &str) -> bool {
        const CHILD: &str = "GROK_TEST_U7_COMPACTION_CHILD";
        if std::env::var(CHILD).as_deref() == Ok(name) {
            return false;
        }
        let home = tempfile::tempdir().unwrap();
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .env(CHILD, name)
            .env("GROK_HOME", home.path())
            .env_remove("GROK_CONFIG")
            .env_remove("GROK_CONFIG_PATH")
            .env_remove("GROK_CAMPAIGNS")
            .env_remove("GROK_CAMPAIGNS_OVERRIDE")
            .env_remove("XAI_API_KEY")
            .env_remove("APEX_LLM_API_KEY")
            .args(["--exact", name, "--nocapture"])
            .stdin(std::process::Stdio::null());
        xai_tty_utils::detach_std_command(&mut command);
        let output = command.output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stdout.contains("running 1 test"),
            "isolated selector must select one test"
        );
        assert!(
            output.status.success(),
            "isolated compaction assertion failed: {stderr}"
        );
        assert!(stdout.contains(&format!("test {name} ... ok")));
        true
    }

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum ExpectedEngine {
        Local,
        Remote,
    }

    #[derive(Debug)]
    struct Case {
        backend: ApiBackend,
        admitted: bool,
        session_token: bool,
        remote: bool,
        family: Option<&'static str>,
        expected_engine: ExpectedEngine,
    }

    struct Fixture {
        actor: Arc<SessionActor>,
        a: RequestTransportBinding,
        b: RequestTransportBinding,
        server_a: MockInferenceServer,
        server_b: MockInferenceServer,
        history: Vec<ConversationItem>,
        refresh_count: Arc<AtomicUsize>,
        _home: tempfile::TempDir,
        _persistence: tokio::sync::mpsc::UnboundedReceiver<PersistenceMsg>,
    }

    async fn fixture(case: &Case) -> Fixture {
        use xai_grok_sampling_types::ReasoningEffort;
        use xai_grok_tools::implementations::grok_build::{
            update_goal::UpdateGoalTool, web_search::WebSearchTool,
        };
        use xai_grok_tools::registry::types::ToolConfig;
        let (gateway_tx, gateway_rx) = tokio::sync::mpsc::unbounded_channel();
        support::drain_gateway(gateway_rx);
        let (persistence_tx, persistence) = tokio::sync::mpsc::unbounded_channel();
        let mut actor =
            support::create_test_actor(0, 384_000, 85, gateway_tx, persistence_tx).await;
        actor.auth_method_id = support::test_auth_method_id("xai.api_key");
        actor.inference_idle_timeout = std::time::Duration::from_secs(19);
        let agent = support::test_agent_with_tools(vec![
            ToolConfig::for_tool::<UpdateGoalTool>(),
            ToolConfig::for_tool::<WebSearchTool>(),
        ])
        .await;
        let bridge = Arc::clone(agent.tool_bridge());
        support::register_stub(&bridge, "mcp__u7__lookup").await;
        let mut policy = agent.compaction_policy().clone();
        policy.two_pass_enabled = false;
        policy.remote_compaction_v2 = case.remote;
        policy.wall_clock_budget_secs = 43;
        *actor.agent.borrow_mut() = xai_grok_agent::Agent::new(
            agent.definition().clone(),
            agent.prompt_context().clone(),
            agent.system_prompt().to_string(),
            bridge,
            agent.reminder_policy().clone(),
            policy,
            vec![HostedTool::WebSearch { options: None }],
            true,
        );
        actor.supports_backend_search.set(true);
        let (manager, home) = support::manager_with_entries();
        actor.models_manager = manager;
        let defs = actor.prepare_tool_definitions().await;
        assert!(defs.iter().any(|d| d.function.name == "web_search"));
        let marked = defs
            .iter()
            .find(|d| d.function.name != "web_search")
            .unwrap()
            .function
            .name
            .clone();
        actor.models_manager.insert_test_entry(
            "u7-operator",
            support::entry_with_deferred_tools("u7-operator", true, &[&marked]),
        );
        actor
            .models_manager
            .set_current_model_id(acp::ModelId::new("u7-operator"));
        let mut entry = support::entry_with_search_flag("u7-source-a", case.admitted);
        entry.info.model_family = case.family.map(Into::into);
        entry.info.tool_search = xai_grok_sampling_types::ToolSearchMode::Server;
        actor.models_manager.insert_test_entry("u7-source-a", entry);
        actor.models_manager.insert_test_entry(
            "u7-installed-b",
            support::entry_with_search_flag("u7-installed-b", !case.admitted),
        );
        let server_a = MockInferenceServer::start().await.unwrap();
        let server_b = MockInferenceServer::start().await.unwrap();
        for server in [&server_a, &server_b] {
            server.set_response("<summary>Retain the request-scoped transport, complete tool schemas, and compaction state. ".to_owned() + "Continue the original user task with the recorded constraints. ".repeat(20).as_str() + "</summary>");
        }
        let mut a = actor
            .chat_state_handle
            .capture_transport_binding()
            .await
            .unwrap();
        a.config.model = "u7-source-a".into();
        a.config.base_url = server_a.url();
        a.config.api_backend = case.backend.clone();
        a.config.context_window = std::num::NonZeroU64::new(384_000).unwrap();
        a.config.reasoning_effort = Some(ReasoningEffort::High);
        a.config.ultra_wire_effort = Some(ReasoningEffort::Medium);
        a.config.supports_search_tool = case.admitted;
        a.config.tool_search = xai_grok_sampling_types::ToolSearchMode::Server;
        a.config.max_completion_tokens = Some(if case.expected_engine == ExpectedEngine::Remote {
            24_000
        } else {
            8192
        });
        a.config.temperature = Some(0.375);
        a.config.top_p = (case.backend != ApiBackend::Messages).then_some(0.625);
        a.config.max_retries = Some(0);
        a.config.extra_headers = indexmap::indexmap! { "x-u7-row".into() => "a".into() };
        a.credentials = xai_chat_state::Credentials {
            route: None,
            api_key: Some("u7-a-key".into()),
            auth_type: xai_chat_state::AuthType::ApiKey,
            alpha_test_key: Some("u7-a-alpha".into()),
            client_version: Some("u7-a-version".into()),
        };
        if case.expected_engine == ExpectedEngine::Remote {
            let mut info = crate::agent::config::ModelInfo::fallback(&a.config.model);
            info.api_backend = ApiBackend::Responses;
            info.model_family = Some("codex".into());
            info.wire_capabilities = Some(xai_grok_sampling_types::WireCapabilities {
                supports_remote_compaction: true,
                ..Default::default()
            });
            a.credentials.route = Some(info.bind(
                &a.config.base_url,
                xai_grok_shell_base::provider::AuthMethod::ApiKey,
            ));
        }
        let mut b = a.clone();
        b.config.model = "u7-installed-b".into();
        b.config.base_url = server_b.url();
        b.config.api_backend = if case.backend == ApiBackend::Messages {
            ApiBackend::Responses
        } else {
            ApiBackend::Messages
        };
        b.config.context_window = std::num::NonZeroU64::new(96_000).unwrap();
        b.config.reasoning_effort = Some(ReasoningEffort::None);
        b.config.ultra_wire_effort = None;
        b.config.supports_search_tool = !case.admitted;
        b.config.extra_headers = indexmap::indexmap! { "x-u7-row".into() => "b".into() };
        b.credentials.api_key = Some("u7-b-key".into());
        b.credentials.alpha_test_key = Some("u7-b-alpha".into());
        b.credentials.client_version = Some("u7-b-version".into());
        let refresh_count = Arc::new(AtomicUsize::new(0));
        if case.session_token {
            let manager = Arc::new(xai_grok_login::AuthManager::new(
                home.path(),
                xai_grok_login::GrokComConfig::default(),
            ));
            manager.hot_swap(xai_grok_login::GrokAuth {
                key: "u7-expired-bearer".into(),
                auth_mode: xai_grok_login::AuthMode::Oidc,
                refresh_token: Some("u7-refresh-token".into()),
                expires_at: Some(chrono::Utc::now() - chrono::Duration::hours(1)),
                ..xai_grok_login::GrokAuth::test_default()
            });
            manager.set_refresher(Arc::new(RefreshFailure(refresh_count.clone())));
            actor.auth_manager = Some(manager);
            actor.auth_method_id = support::test_auth_method_id("cached_token");
            actor.model_auth_memo.replace(Some(ModelAuthMemo {
                model_id: a.config.model.clone(),
                facts: crate::agent::config::ModelAuthFacts {
                    byok: crate::agent::auth_method::ModelByok::NotByok,
                    auth_scheme: xai_grok_sampler::AuthScheme::Bearer,
                },
                provider: None,
            }));
        }
        actor
            .chat_state_handle
            .install_transport_binding(a.clone())
            .await
            .unwrap();
        let history = vec![
            ConversationItem::system("u7 system instructions"),
            ConversationItem::user("original task ".to_owned() + "x".repeat(24_000).as_str()),
            ConversationItem::assistant("prior work ".to_owned() + "y".repeat(16_000).as_str()),
            ConversationItem::user("continue the original task"),
        ];
        actor
            .chat_state_handle
            .replace_conversation(history.clone());
        actor.chat_state_handle.get_conversation().await;
        Fixture {
            actor: Arc::new(actor),
            a,
            b,
            server_a,
            server_b,
            history,
            refresh_count,
            _home: home,
            _persistence: persistence,
        }
    }

    struct LegacySurface {
        tools: Vec<ToolSpec>,
        hosted: Vec<HostedTool>,
        search_admission: Option<xai_grok_sampling_types::SearchAdmission>,
        token_kind: &'static str,
        token_input: serde_json::Value,
        tokens: u64,
    }

    async fn legacy_surface(actor: &SessionActor) -> LegacySurface {
        let bridge = actor.agent.borrow().tool_bridge().clone();
        assert!(
            bridge
                .tool_definitions()
                .await
                .iter()
                .any(|d| d.function.name == "mcp__u7__lookup"),
            "registered MCP exclusion control must exist"
        );
        let defs = actor.prepare_tool_definitions().await;
        assert!(!defs.iter().any(|d| d.function.name == "mcp__u7__lookup"));
        let hosted = actor.hosted_tools_for_turn();
        assert_eq!(hosted.is_empty(), !actor.backend_search_active());
        let active = actor.backend_search_active();
        let full_defs: Vec<ToolDefinition> = defs
            .iter()
            .filter(|d| !active || d.function.name != "web_search")
            .cloned()
            .collect();
        let full: Vec<ToolSpec> = full_defs.iter().cloned().map(ToolSpec::from).collect();
        let prepared = actor.turn_base_tool_specs(&defs);
        assert!(
            prepared
                .iter()
                .any(|t| t.exposure == ToolExposure::Deferred)
        );
        assert!(full.iter().all(|t| t.exposure == ToolExposure::Immediate));
        assert_ne!(
            serde_json::to_value(&prepared).unwrap(),
            serde_json::to_value(&full).unwrap(),
            "legacy conversions must be distinguishable"
        );
        let (request, _) = f10_primary_request(actor).await;
        LegacySurface {
            tokens: xai_chat_state::estimate_tool_specs_tokens(&request.tools),
            token_kind: "specs",
            token_input: serde_json::to_value(&request.tools).unwrap(),
            tools: request.tools,
            hosted,
            search_admission: request.search_admission,
        }
    }

    fn assert_binding(actual: &RequestTransportBinding, expected: &RequestTransportBinding) {
        assert_eq!(
            serde_json::to_value(&actual.config).unwrap(),
            serde_json::to_value(&expected.config).unwrap()
        );
        assert_eq!(actual.credentials, expected.credentials);
    }

    fn assert_compact_prefix(
        fixture: &Fixture,
        surface: &LegacySurface,
        request: &ConversationRequest,
    ) {
        let row = &fixture.a.config;
        let session_id = fixture.actor.session_info.id.0.to_string();
        assert_eq!(request.model.as_deref(), Some(row.model.as_str()));
        assert_eq!(
            serde_json::to_value(&request.items).unwrap(),
            serde_json::to_value(&fixture.history[1..]).unwrap()
        );
        assert_eq!(
            serde_json::to_value(&request.tools).unwrap(),
            serde_json::to_value(&surface.tools).unwrap()
        );
        assert_eq!(request.hosted_tools, surface.hosted);
        assert_eq!(request.search_admission, surface.search_admission);
        assert_eq!(request.max_output_tokens, row.max_completion_tokens);
        assert_eq!(request.reasoning_effort, row.reasoning_effort);
        assert_eq!(request.cache_ttl, row.cache_ttl);
        assert_eq!(
            request.x_grok_session_id.as_deref(),
            Some(session_id.as_str())
        );
        assert_eq!(
            request.prompt_cache_key.as_deref(),
            Some(session_id.as_str())
        );
        assert!(
            request
                .x_grok_req_id
                .as_deref()
                .is_some_and(|id| id.starts_with("xai-compact-"))
        );
    }

    fn assert_inputs(
        fixture: &Fixture,
        case: &Case,
        trace: &Trace,
        surface: &LegacySurface,
        expected_config: &xai_grok_sampler::SamplerConfig,
        two_pass: bool,
    ) {
        assert_eq!(trace.captured.len(), 1, "one atomic capture per sender");
        assert_binding(&trace.captured[0], &fixture.a);
        let inputs = trace
            .inputs
            .as_ref()
            .expect("production generator boundary reached");
        assert_eq!(inputs.site, if two_pass { "two-pass" } else { "full" });
        assert!(
            !inputs.tools.iter().any(|t| t.name == "mcp__u7__lookup"),
            "compaction must exclude registered MCP tools"
        );
        assert_eq!(
            (serde_json::to_value(&inputs.tools).unwrap(), &inputs.hosted),
            (
                serde_json::to_value(&surface.tools).unwrap(),
                &surface.hosted
            ),
            "each compaction sender retains its own complete legacy tool conversion"
        );
        assert_eq!(
            (inputs.token_kind, &inputs.token_input, inputs.tool_tokens),
            (surface.token_kind, &surface.token_input, surface.tokens),
            "token accounting consumes the exact separate legacy surface"
        );
        let expected_history = if two_pass {
            two_pass_history(&fixture.history)
        } else {
            fixture.history.clone()
        };
        assert_eq!(
            serde_json::to_value(&inputs.history).unwrap(),
            serde_json::to_value(&expected_history).unwrap(),
            "sender preserves its history preparation"
        );
        assert_eq!(
            serde_json::to_value(&inputs.config).unwrap(),
            serde_json::to_value(expected_config).unwrap(),
            "generator config remains completely on captured A"
        );
        let reconstructed = trace.reconstruction.as_ref().unwrap();
        assert_eq!(
            serde_json::to_value(reconstructed).unwrap(),
            serde_json::to_value(expected_config).unwrap()
        );
        assert!(Arc::ptr_eq(
            inputs.config.header_injector.as_ref().unwrap(),
            reconstructed.header_injector.as_ref().unwrap()
        ));
        match (
            &inputs.config.bearer_resolver,
            &reconstructed.bearer_resolver,
        ) {
            (Some(a), Some(b)) => assert!(Arc::ptr_eq(a, b)),
            (None, None) => assert!(!inputs.config.uses_session_token),
            _ => panic!("sender lost live resolver identity"),
        }
        assert_eq!(
            inputs.client_backend, case.backend,
            "client and generator use the same captured backend"
        );
        assert_eq!(
            (
                inputs.idle_timeout,
                inputs.wall_clock_budget_secs,
                format!("{:?}", inputs.tool_choice)
            ),
            (
                std::time::Duration::from_secs(19),
                43,
                format!("{:?}", fixture.actor.compaction.tool_choice)
            )
        );
        assert_eq!(
            (
                trace.reconstruction_refreshes,
                trace.before_send_refreshes,
                fixture.refresh_count.load(Ordering::SeqCst)
            ),
            (0, 0, 0),
            "a loopback API-key route must never ask the session authority for a bearer"
        );
        if case.expected_engine == ExpectedEngine::Remote {
            let request = trace
                .remote_request
                .as_ref()
                .expect("actual remote compact request reached");
            assert_compact_prefix(fixture, surface, request);
        } else {
            assert!(trace.remote_request.is_none());
        }
    }

    fn two_pass_history(history: &[ConversationItem]) -> Vec<ConversationItem> {
        let mut items = history.to_vec();
        items.push(ConversationItem::user(build_compaction_prompt(None, false)));
        items
    }

    async fn run_sender(fixture: &Fixture, case: &Case, two_pass: bool) -> bool {
        if case.expected_engine == ExpectedEngine::Remote {
            fixture
                .server_a
                .enqueue_response("/v1/responses/compact", compact_success());
        }
        if two_pass {
            fixture
                .actor
                .two_pass_sample(two_pass_history(&fixture.history))
                .await
                .is_some()
        } else {
            let result = fixture.actor.run_compact().await;
            assert!(
                result.is_ok()
                    || result
                        .as_ref()
                        .is_err_and(|e| crate::sampling::error::error_code_from_data(e)
                            == Some(PREFIX_CHANGED_CODE)),
                "local compaction unexpectedly failed: {result:?}"
            );
            result.is_ok()
        }
    }

    async fn exercise_sender(case: Case, two_pass: bool) {
        let fixture = fixture(&case).await;
        let surface = legacy_surface(&fixture.actor).await;
        let mut baseline_tools = None;
        for interleave in [false, true] {
            fixture
                .actor
                .chat_state_handle
                .install_transport_binding(fixture.a.clone())
                .await
                .unwrap();
            fixture
                .actor
                .chat_state_handle
                .replace_conversation(fixture.history.clone());
            fixture.actor.chat_state_handle.get_conversation().await;
            fixture.refresh_count.store(0, Ordering::SeqCst);
            let expected_config = fixture
                .actor
                .assemble_sampler_config_without_refresh(&fixture.a)
                .await;
            let guard = TraceGuard::new(
                interleave.then(|| fixture.b.clone()),
                fixture.refresh_count.clone(),
            );
            let before = fixture.server_a.requests().len();
            let succeeded = run_sender(&fixture, &case, two_pass).await;
            let trace = guard.take();
            if interleave && !two_pass {
                assert!(!succeeded);
                assert!(trace.inputs.is_none());
                assert_eq!(fixture.server_a.requests().len(), before);
                assert!(fixture.server_b.requests().is_empty());
                continue;
            }
            assert_eq!(
                trace.remote_request.is_some(),
                case.expected_engine == ExpectedEngine::Remote,
                "compaction arm for row {case:?}"
            );
            assert!(
                fixture.server_b.requests().is_empty(),
                "{} transport must never use installed B",
                if two_pass { "two-pass" } else { "full" }
            );
            let requests = fixture.server_a.requests();
            assert_eq!(
                requests.len(),
                before
                    + if two_pass || case.expected_engine == ExpectedEngine::Remote {
                        1
                    } else {
                        3
                    },
                "one eligible warm attempt or three cold passes"
            );
            let request = requests.last().unwrap();
            assert_eq!(
                request.path,
                if case.backend == ApiBackend::Messages {
                    "/v1/messages"
                } else if case.expected_engine == ExpectedEngine::Remote {
                    "/v1/responses/compact"
                } else {
                    "/v1/responses"
                }
            );
            assert_eq!(
                request.authorization.as_deref(),
                Some("Bearer u7-a-key"),
                "captured source credentials reach the actual send"
            );
            assert_eq!(request.header("x-u7-row"), Some("a"));
            let body = request.body.as_ref().unwrap();
            assert_eq!(body["model"], fixture.a.config.model);
            assert_eq!(
                succeeded,
                two_pass || !interleave,
                "only the captured binding may install the sampled summary"
            );
            assert_inputs(
                &fixture,
                &case,
                &trace,
                &surface,
                &expected_config,
                two_pass,
            );
            if let Some(expected) = &baseline_tools {
                assert_eq!(
                    &body["tools"], expected,
                    "actual complete wire tools retain the sender's no-switch baseline"
                );
            } else {
                baseline_tools = Some(body["tools"].clone());
            }
            if interleave {
                assert_binding(
                    &fixture
                        .actor
                        .chat_state_handle
                        .capture_transport_binding()
                        .await
                        .unwrap(),
                    &fixture.b,
                );
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn two_pass_sender_keeps_bound_transport_and_legacy_tools() {
        const NAME: &str = "session::acp_session::compaction::binding_tests::two_pass_sender_keeps_bound_transport_and_legacy_tools";
        if isolated(NAME) {
            return;
        }
        tokio::task::LocalSet::new()
            .run_until(async {
                for (backend, admitted) in [
                    (ApiBackend::Messages, true),
                    (ApiBackend::Messages, false),
                    (ApiBackend::Responses, true),
                ] {
                    exercise_sender(
                        Case {
                            backend,
                            admitted,
                            session_token: false,
                            remote: false,
                            family: None,
                            expected_engine: ExpectedEngine::Local,
                        },
                        true,
                    )
                    .await;
                }
                exercise_sender(
                    Case {
                        backend: ApiBackend::Responses,
                        admitted: true,
                        session_token: true,
                        remote: false,
                        family: None,
                        expected_engine: ExpectedEngine::Local,
                    },
                    true,
                )
                .await;
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn full_sender_keeps_bound_transport_and_legacy_tools() {
        const NAME: &str = "session::acp_session::compaction::binding_tests::full_sender_keeps_bound_transport_and_legacy_tools";
        if isolated(NAME) {
            return;
        }
        tokio::task::LocalSet::new()
            .run_until(async {
                for (backend, admitted) in [
                    (ApiBackend::Messages, true),
                    (ApiBackend::Messages, false),
                    (ApiBackend::Responses, true),
                ] {
                    exercise_sender(
                        Case {
                            backend,
                            admitted,
                            session_token: false,
                            remote: false,
                            family: None,
                            expected_engine: ExpectedEngine::Local,
                        },
                        false,
                    )
                    .await;
                }
                exercise_sender(
                    Case {
                        backend: ApiBackend::Responses,
                        admitted: true,
                        session_token: true,
                        remote: false,
                        family: None,
                        expected_engine: ExpectedEngine::Local,
                    },
                    false,
                )
                .await;
                exercise_sender(
                    Case {
                        backend: ApiBackend::Responses,
                        admitted: true,
                        session_token: false,
                        remote: true,
                        family: Some("codex"),
                        expected_engine: ExpectedEngine::Remote,
                    },
                    false,
                )
                .await;
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn full_sender_engine_follows_flag_backend_and_family() {
        const NAME: &str = "session::acp_session::compaction::binding_tests::full_sender_engine_follows_flag_backend_and_family";
        if isolated(NAME) {
            return;
        }
        tokio::task::LocalSet::new()
            .run_until(async {
                for case in [
                    Case {
                        backend: ApiBackend::Responses,
                        admitted: true,
                        session_token: false,
                        remote: false,
                        family: Some("codex"),
                        expected_engine: ExpectedEngine::Local,
                    },
                    Case {
                        backend: ApiBackend::Responses,
                        admitted: true,
                        session_token: false,
                        remote: true,
                        family: None,
                        expected_engine: ExpectedEngine::Local,
                    },
                    Case {
                        backend: ApiBackend::Messages,
                        admitted: true,
                        session_token: false,
                        remote: true,
                        family: Some("codex"),
                        expected_engine: ExpectedEngine::Local,
                    },
                ] {
                    exercise_sender(case, false).await;
                }
            })
            .await;
    }

    pub(super) fn record_refresh(site: &'static str, model: &str, base_url: &str) {
        TRACE.with(|trace| {
            if let Some(trace) = trace.borrow_mut().as_mut() {
                assert!(trace.refreshes.len() < 32);
                trace
                    .refreshes
                    .push((site, model.to_owned(), base_url.to_owned()));
            }
        });
    }

    fn retry_error(status: u16) -> ScriptedResponse {
        let mut response = ScriptedResponse::json(
            status,
            serde_json::json!({
                "error": {"type": "u8_fixture_error", "message": "u8 terminal fixture rejection"}
            }),
        );
        response.headers.push(("retry-after".into(), "0".into()));
        response
    }

    fn compact_success() -> ScriptedResponse {
        ScriptedResponse::json(
            200,
            serde_json::json!({
                "id":"complete", "object":"response.compaction",
                "output":[
                  {"type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"Keep the completed work and all constraints. ".repeat(20)}]},
                  {"type":"compaction","encrypted_content":"opaque"}
                ]
            }),
        )
    }

    #[tokio::test(flavor = "current_thread")]
    async fn compact_refusal_after_partial_never_retries_or_publishes() {
        const NAME: &str = "session::acp_session::compaction::binding_tests::compact_refusal_after_partial_never_retries_or_publishes";
        if isolated(NAME) {
            return;
        }
        tokio::task::LocalSet::new()
            .run_until(async {
                for remote in [false, true] {
                    let mut fixture = fixture(&Case {
                        backend: ApiBackend::Responses,
                        admitted: true,
                        session_token: false,
                        remote,
                        family: remote.then_some("codex"),
                        expected_engine: if remote {
                            ExpectedEngine::Remote
                        } else {
                            ExpectedEngine::Local
                        },
                    })
                    .await;
                    let events = ["response.output_text.delta", "response.refusal.delta"]
                        .into_iter()
                        .enumerate()
                        .map(|(sequence, name)| {
                            xai_grok_test_support::SseEvent::with_event(name, serde_json::json!({
                            "type": name, "output_index": 0, "content_index": 0,
                            "item_id": "msg", "sequence_number": sequence,
                            "delta": if sequence == 0 { "partial summary" } else { "declined" }
                        }).to_string())
                        })
                        .collect();
                    if remote {
                        fixture.server_a.enqueue_response("/v1/responses/compact", ScriptedResponse::json(200, serde_json::json!({
                            "id":"policy", "status":"completed", "output":[{"type":"message", "role":"assistant", "content":[
                                {"type":"output_text","text":"partial"}, {"type":"refusal","refusal":"declined"}
                            ]}]
                        })));
                    } else {
                        fixture.server_a.enqueue_response("/v1/responses", ScriptedResponse::sse(events));
                    }
                    let error = fixture.actor.run_compact().await.unwrap_err();
                    assert_eq!(
                        crate::sampling::error::error_code_from_data(&error),
                        Some("compact_refused")
                    );
                    assert_eq!(fixture.server_a.requests().len(), 1);
                    assert!(fixture.server_b.requests().is_empty());
                    let actual = fixture.actor.chat_state_handle.get_conversation().await;
                    assert_eq!(
                        serde_json::to_value(actual).unwrap(),
                        serde_json::to_value(&fixture.history).unwrap()
                    );
                    assert!(
                        !std::iter::from_fn(|| fixture._persistence.try_recv().ok()).any(
                            |msg| matches!(
                                msg,
                                PersistenceMsg::CompactionCheckpoint(_)
                                    | PersistenceMsg::CompactionSegment(_)
                            )
                        )
                    );
                }
            })
            .await;
    }

    fn assert_refreshes(
        actual: &[(&'static str, String, String)],
        sites: &[&'static str],
        binding: &RequestTransportBinding,
        message: &str,
    ) {
        let expected: Vec<_> = sites
            .iter()
            .map(|site| {
                (
                    *site,
                    binding.config.model.clone(),
                    binding.config.base_url.clone(),
                )
            })
            .collect();
        assert_eq!(actual, expected, "{message}");
    }

    // Construct the same client as a remote retry without sending a session
    // credential to a loopback server. The installed row changes mid-attempt.
    async fn trusted_session_preflight_keeps_captured_binding() {
        let fixture = fixture(&Case {
            backend: ApiBackend::Responses,
            admitted: true,
            session_token: true,
            remote: true,
            family: Some("codex"),
            expected_engine: ExpectedEngine::Remote,
        })
        .await;
        let mut source = fixture.a.clone();
        source.config.base_url = crate::agent::config::XAI_API_BASE_URL_DEFAULT.into();
        source.credentials.auth_type = xai_chat_state::AuthType::SessionToken;
        source.credentials.api_key = None;
        source.credentials.route = None;
        let initial = fixture
            .actor
            .assemble_sampler_config_without_refresh(&source)
            .await;
        assert!(initial.uses_session_token);
        let resolver = initial.bearer_resolver.expect("trusted session");
        assert!(resolver.current_bearer().is_none());
        fixture
            .actor
            .chat_state_handle
            .install_transport_binding(fixture.b.clone())
            .await
            .unwrap();
        fixture
            .actor
            .auth_manager
            .as_ref()
            .unwrap()
            .hot_swap(xai_grok_login::GrokAuth {
                key: "u8-live-rotated-bearer".into(),
                auth_mode: xai_grok_login::AuthMode::Oidc,
                refresh_token: Some("u8-refresh-token".into()),
                expires_at: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
                ..xai_grok_login::GrokAuth::test_default()
            });
        let guard = TraceGuard::new(None, fixture.refresh_count.clone());
        let _client = fixture
            .actor
            .prepare_chat_completion_from_binding(&mut source, false)
            .await
            .unwrap();
        assert_refreshes(
            &guard.take().refreshes,
            &["preflight", "gated_auth"],
            &source,
            "one preflight and gated session lookup on the original trusted route",
        );
        assert_eq!(
            resolver.current_bearer().as_deref(),
            Some("u8-live-rotated-bearer")
        );
        assert_binding(
            &fixture
                .actor
                .chat_state_handle
                .capture_transport_binding()
                .await
                .unwrap(),
            &fixture.b,
        );
        assert!(fixture.server_a.requests().is_empty());
        assert!(fixture.server_b.requests().is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn prefire_reuses_only_an_unchanged_prefix_in_the_same_generation() {
        const NAME: &str = "session::acp_session::compaction::binding_tests::prefire_reuses_only_an_unchanged_prefix_in_the_same_generation";
        if isolated(NAME) {
            return;
        }
        tokio::task::LocalSet::new()
            .run_until(async {
                let fixture = fixture(&Case {
                    backend: ApiBackend::Responses,
                    admitted: true,
                    session_token: false,
                    remote: false,
                    family: None,
                    expected_engine: ExpectedEngine::Local,
                })
                .await;
                let actor = &fixture.actor;
                let note = actor
                    .run_prefire_pinned(actor.pin_compaction().await)
                    .await
                    .unwrap();
                let prompt = note.prompt.clone();
                actor
                    .chat_state_handle
                    .push_user_message(ConversationItem::user("new tail"));
                let mut pin = actor.pin_compaction().await.unwrap();
                assert!(pin.items.len() > note.head.item_count);
                pin.prefired = Some(note);
                assert!(pin.cached_older(&prompt).is_some());
                assert!(pin.cached_older("changed goal").is_none());
                let original = std::mem::replace(
                    &mut pin.items[0],
                    ConversationItem::system("changed prefix"),
                );
                assert!(pin.cached_older(&prompt).is_none());
                pin.items[0] = original;
                actor.compaction.cancel.request_cancel();
                pin.stop = actor.compaction.cancel.ticket();
                assert!(pin.cached_older(&prompt).is_none());
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn compaction_cold_rejects_empty_notes_and_never_retries_a_partial_merge() {
        const NAME: &str = "session::acp_session::compaction::binding_tests::compaction_cold_rejects_empty_notes_and_never_retries_a_partial_merge";
        if isolated(NAME) {
            return;
        }
        tokio::task::LocalSet::new()
            .run_until(async {
                use xai_grok_test_support::sse;
                for stage in 0..4 {
                    let fixture = fixture(&Case {
                        backend: ApiBackend::Responses,
                        admitted: true,
                        session_token: false,
                        remote: false,
                        family: None,
                        expected_engine: ExpectedEngine::Local,
                    })
                    .await;
                    let chat = &fixture.actor.chat_state_handle;
                    let before =
                        xai_chat_state::CompactionSnapshot::of(&chat.get_conversation().await);
                    let older = "older-only constraint ".repeat(300);
                    let recent = "latest user intent ".repeat(32);
                    for text in [&older, &recent].into_iter().take(stage) {
                        fixture.server_a.enqueue_response(
                            "/v1/responses",
                            ScriptedResponse::sse(sse::responses_api_script_exact(
                                text,
                                "u7-source-a",
                            )),
                        );
                    }
                    let rejected = if stage == 3 {
                        ScriptedResponse::json(
                            400,
                            serde_json::json!({"error":{
                                "code":"context_length_exceeded", "type":"invalid_request_error",
                                "message":"maximum context length exceeded"
                            }}),
                        )
                    } else {
                        let invalid = [
                            "<summary></summary>",
                            "<analysis>draft</analysis>",
                            "<summary> </summary>",
                        ];
                        ScriptedResponse::sse(sse::responses_api_script_exact(
                            invalid[stage],
                            "u7-source-a",
                        ))
                    };
                    fixture.server_a.enqueue_response("/v1/responses", rejected);
                    assert!(fixture.actor.run_compact().await.is_err());
                    assert_eq!(fixture.server_a.requests().len(), stage.min(2) + 1);
                    assert!(before.matches(&chat.get_conversation().await));
                    assert_eq!(chat.get_last_compaction_prompt_index().await, None);
                }
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn compaction_cold_anchor_preserves_tags_and_whitespace_after_reopen() {
        const NAME: &str = "session::acp_session::compaction::binding_tests::compaction_cold_anchor_preserves_tags_and_whitespace_after_reopen";
        if isolated(NAME) {
            return;
        }
        tokio::task::LocalSet::new()
            .run_until(async {
                use xai_grok_test_support::sse;
                let mut fixture = fixture(&Case {
                    backend: ApiBackend::Responses,
                    admitted: true,
                    session_token: false,
                    remote: false,
                    family: None,
                    expected_engine: ExpectedEngine::Local,
                })
                .await;
                let (_root, _owner, chat, dir) =
                    crate::session::persistence::store_actor::tests::test_store().await;
                chat.install_transport_binding(fixture.a.clone())
                    .await
                    .unwrap();
                assert!(
                    chat.replace_conversation_guarded_acked(fixture.history)
                        .await
                );
                Arc::get_mut(&mut fixture.actor).unwrap().chat_state_handle = chat;
                let body = "Preserve all earlier constraints and unresolved tasks. ".repeat(12);
                let recent = format!("  <summary>{body}keep this text</summary>\n\n\n  μ\t  \r\n");
                let merged = format!("<analysis>discard this scratchpad</analysis><summary>{body}older note</summary>");
                for text in [body.as_str(), &recent, &merged] {
                    fixture.server_a.enqueue_response(
                        "/v1/responses",
                        ScriptedResponse::sse(sse::responses_api_script_exact(text, "u7-source-a")),
                    );
                }
                fixture.actor.run_compact().await.unwrap();
                let expected =
                    format!("older note\n<recent-state-anchor>\n{recent}\n</recent-state-anchor>");
                let reader = crate::session::SessionTranscriptReader::open(&dir).unwrap();
                for rows in [
                    fixture.actor.chat_state_handle.get_conversation().await,
                    reader.chat_history().unwrap(),
                ] {
                    let texts = rows
                        .iter()
                        .map(ConversationItem::text_content)
                        .collect::<Vec<_>>()
                        .join("\n");
                    assert_eq!(texts.matches(&expected).count(), 1);
                    assert!(!texts.contains("discard this scratchpad"));
                }
                assert_eq!(reader.updates().unwrap().len(), 1);
                assert_eq!(fixture.server_a.requests().len(), 3);
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn compaction_native_and_canonical_receipts_round_trip_together() {
        const NAME: &str = "session::acp_session::compaction::binding_tests::compaction_native_and_canonical_receipts_round_trip_together";
        if isolated(NAME) {
            return;
        }
        tokio::task::LocalSet::new()
            .run_until(async {
                use xai_grok_sampling_types::HistoryProjector;
                let mut fixture = fixture(&Case {
                    backend: ApiBackend::Responses,
                    admitted: true,
                    session_token: false,
                    remote: true,
                    family: Some("codex"),
                    expected_engine: ExpectedEngine::Remote,
                })
                .await;
                let (_root, _owner, chat, dir) =
                    crate::session::persistence::store_actor::tests::test_store().await;
                chat.install_transport_binding(fixture.a.clone())
                    .await
                    .unwrap();
                assert!(
                    chat.replace_conversation_guarded_acked(fixture.history)
                        .await
                );
                Arc::get_mut(&mut fixture.actor).unwrap().chat_state_handle = chat;
                fixture
                    .server_a
                    .enqueue_response("/v1/responses/compact", compact_success());
                fixture.actor.run_compact().await.unwrap();
                assert_eq!(fixture.server_a.requests().len(), 1);
                let reader = crate::session::SessionTranscriptReader::open(&dir).unwrap();
                let rows = reader.chat_history().unwrap();
                let views: Vec<_> = rows
                    .iter()
                    .filter(|row| HistoryProjector::compaction_native(row).is_some())
                    .collect();
                assert_eq!(views.len(), 1);
                assert!(
                    views[0]
                        .text_content()
                        .starts_with("Summary:\nKeep the completed work")
                );
                assert_eq!(reader.updates().unwrap().len(), 1);
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn compaction_one_warm_attempt_then_three_cold_passes() {
        const NAME: &str = "session::acp_session::compaction::binding_tests::compaction_one_warm_attempt_then_three_cold_passes";
        if isolated(NAME) {
            return;
        }
        tokio::task::LocalSet::new().run_until(async {
            trusted_session_preflight_keeps_captured_binding().await;
            for response in [
                retry_error(401), retry_error(429),
                ScriptedResponse::json(200, serde_json::json!({"status":"incomplete","output":[]})),
                ScriptedResponse::json(200, serde_json::json!({"id":"t","status":"completed","output":[{"type":"function_call","name":"read"}]})),
                ScriptedResponse::json(200, serde_json::json!({"id":"t","status":"completed","output":[{"type":"compaction","encrypted_content":"opaque"}]})),
                ScriptedResponse::text(200, "{"),
            ] {
                let fixture = fixture(&Case {
                    backend:ApiBackend::Responses, admitted:true, session_token:false,
                    remote:true, family:Some("codex"), expected_engine:ExpectedEngine::Remote
                }).await;
                fixture.server_a.enqueue_response("/v1/responses/compact",response);
                let guard = TraceGuard::new(None,fixture.refresh_count.clone());
                fixture.actor.run_compact().await.unwrap();
                let trace = guard.take();
                assert!(trace.remote_request.is_some());
                assert_eq!(fixture.refresh_count.load(Ordering::SeqCst),0);
                let requests = fixture.server_a.requests();
                assert_eq!(requests.iter().map(|r|r.path.as_str()).collect::<Vec<_>>(),[
                    "/v1/responses/compact","/v1/responses","/v1/responses","/v1/responses"
                ]);
                for (req, instruction) in requests[1..].iter().zip(["Summarize the older history", "Record recent state", "Merge the older history"]) {
                    assert!(req.body.as_ref().unwrap().to_string().contains(instruction));
                }
                let installed = fixture.actor.chat_state_handle.get_conversation().await;
                assert_eq!(installed.iter().filter(|r|r.text_content().contains("<recent-state-anchor>")).count(),1);
                assert!(fixture.server_b.requests().is_empty());
            }
        }).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn compaction_stop_and_head_changes_prevent_the_next_send_or_install() {
        use xai_grok_test_support::{InferenceEndpoint, InferenceRequestMatcher, sse};
        const NAME: &str = "session::acp_session::compaction::binding_tests::compaction_stop_and_head_changes_prevent_the_next_send_or_install";
        if isolated(NAME) {
            return;
        }
        tokio::task::LocalSet::new()
            .run_until(async {
                for stop in [true, false] {
                    for (stage, instruction) in [
                        "",
                        "Summarize the older history",
                        "Record recent state",
                        "Merge the older history",
                        "",
                    ]
                    .into_iter()
                    .enumerate()
                    {
                        let fixture = fixture(&Case {
                            backend: ApiBackend::Responses,
                            admitted: true,
                            session_token: false,
                            remote: false,
                            family: None,
                            expected_engine: ExpectedEngine::Local,
                        })
                        .await;
                        let actor = fixture.actor.clone();
                        let change =
                            move || async move {
                                if stop {
                                    actor.compaction.cancel.request_cancel();
                                } else {
                                    actor.chat_state_handle.push_user_message(
                                        ConversationItem::user("accepted after pin"),
                                    );
                                    actor.chat_state_handle.get_conversation().await;
                                }
                            };
                        let result = if instruction.is_empty() {
                            let slot = if stage == 0 {
                                &AFTER_HISTORY_READ
                            } else {
                                &AFTER_RETENTION_READ
                            };
                            slot.with(|s| s.replace(Some(Box::new(move || Box::pin(change())))));
                            fixture.actor.run_compact().await
                        } else {
                            let response = || {
                                ScriptedResponse::sse(sse::responses_api_script_exact(
                                    &"preserve this history ".repeat(30),
                                    "u7-source-a",
                                ))
                            };
                            let mut foreground = fixture.server_a.expect_response_blocked(
                                format!("turn {stage}"),
                                InferenceRequestMatcher::foreground_containing(
                                    InferenceEndpoint::Responses,
                                    instruction,
                                ),
                                response(),
                            );
                            let mut auxiliary = fixture.server_a.expect_response_blocked(
                                format!("side {stage}"),
                                InferenceRequestMatcher::auxiliary_containing(
                                    InferenceEndpoint::Responses,
                                    instruction,
                                ),
                                response(),
                            );
                            let actor = fixture.actor.clone();
                            let job =
                                tokio::task::spawn_local(async move { actor.run_compact().await });
                            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                                tokio::select! {
                                    _ = foreground.wait_blocked() => {}
                                    _ = auxiliary.wait_blocked() => {}
                                }
                            })
                            .await
                            .unwrap_or_else(|_| {
                                panic!(
                                    "stage {stage} was not reached after {} requests",
                                    fixture.server_a.requests().len()
                                )
                            });
                            change().await;
                            foreground.release();
                            auxiliary.release();
                            job.await.unwrap()
                        };
                        assert!(result.is_err(), "stage {stage}");
                        assert_eq!(fixture.server_a.requests().len(), stage.min(3));
                        let rows = fixture.actor.chat_state_handle.get_conversation().await;
                        assert_eq!(rows.len(), fixture.history.len() + usize::from(!stop));
                        assert_eq!(
                            serde_json::to_value(&rows[..fixture.history.len()]).unwrap(),
                            serde_json::to_value(&fixture.history).unwrap()
                        );
                        assert!(fixture.server_b.requests().is_empty());
                    }
                }
            })
            .await;
    }

    async fn candidate_builtin_surface(actor: &SessionActor) -> LegacySurface {
        let defs = actor.prepare_tool_definitions().await;
        assert!(
            defs.iter()
                .any(|definition| definition.function.name == "web_search")
        );
        assert!(
            !defs
                .iter()
                .any(|definition| definition.function.name == "mcp__u7__lookup")
        );
        let active = actor.backend_search_active();
        let filtered: Vec<_> = defs
            .into_iter()
            .filter(|definition| !active || definition.function.name != "web_search")
            .collect();
        let prepared = actor.turn_base_tool_specs(&filtered);
        let ordinary: Vec<_> = filtered.iter().cloned().map(ToolSpec::from).collect();
        assert!(
            prepared
                .iter()
                .any(|spec| spec.exposure == ToolExposure::Deferred)
        );
        assert!(
            ordinary
                .iter()
                .all(|spec| spec.exposure == ToolExposure::Immediate)
        );
        assert_ne!(
            serde_json::to_value(&prepared).unwrap(),
            serde_json::to_value(&ordinary).unwrap(),
            "U5 operator exposure distinguishes the two landed conversions"
        );
        assert_eq!(
            ordinary.iter().any(|spec| spec.name == "web_search"),
            !active
        );
        let hosted = actor.hosted_tools_for_turn();
        assert_eq!(hosted.is_empty(), !active);
        legacy_surface(actor).await
    }

    async fn register_compaction_candidate(actor: &SessionActor) {
        use xai_grok_tools::types::tool::ToolNamespace;
        let schema = serde_json::json!({
            "type": "object",
            "properties": {"query": {"type": "string"}, "limit": {"type": "integer"}},
            "required": ["query"],
            "additionalProperties": false
        });
        let bridge = actor.agent.borrow().tool_bridge().clone();
        bridge
            .register_mcp_tools(
                "u5__lookup".into(),
                support::StubMcpTool("u5__lookup"),
                Some(schema.clone()),
            )
            .unwrap();
        assert!(xai_grok_mcp::servers::parse_mcp_qualified_name("u5__lookup").is_some());
        let typed: Vec<_> = bridge
            .toolset()
            .tools_namespaced()
            .into_iter()
            .filter(|(definition, _)| definition.function.name == "u5__lookup")
            .collect();
        assert_eq!(typed.len(), 1);
        assert_eq!(typed[0].1, ToolNamespace::MCP);
        let expected = vec![ToolSpec {
            name: "u5__lookup".into(),
            description: Some("stub MCP tool".into()),
            parameters: schema,
            exposure: ToolExposure::Immediate,

            namespace: None,
        }];
        let (prepared, _) = actor.prepare_native_tool_candidates_timed().await;
        assert_eq!(
            serde_json::to_value(&prepared.mcp_specs).unwrap(),
            serde_json::to_value(&expected).unwrap(),
            "U5 has a real parser-qualified candidate distinct from the inherited invalid stub"
        );
        let mut row = actor
            .chat_state_handle
            .capture_transport_binding()
            .await
            .unwrap()
            .config;
        row.api_backend = ApiBackend::Messages;
        row.supports_search_tool = true;
        let selected = actor
            .turn_native_tool_candidates(&prepared)
            .select_for_row(&row);
        let selected_mcp: Vec<_> = selected
            .into_iter()
            .filter(|spec| spec.name == "u5__lookup")
            .collect();
        let mut expected = expected;
        expected[0].exposure = ToolExposure::Deferred;
        assert_eq!(
            serde_json::to_value(&selected_mcp).unwrap(),
            serde_json::to_value(&expected).unwrap()
        );
    }

    async fn exercise_candidate_surface(case: Case, two_pass: bool, backend_search: bool) {
        let baseline = fixture(&case).await;
        let candidate = fixture(&case).await;
        for fixture in [&baseline, &candidate] {
            fixture.actor.supports_backend_search.set(backend_search);
        }
        let surface = candidate_builtin_surface(&baseline.actor).await;
        register_compaction_candidate(&candidate.actor).await;
        let mut baseline_wire_tools = None;
        for (index, (fixture, interleave)) in
            [(&baseline, false), (&candidate, false), (&candidate, true)]
                .into_iter()
                .enumerate()
        {
            fixture
                .actor
                .chat_state_handle
                .install_transport_binding(fixture.a.clone())
                .await
                .unwrap();
            fixture
                .actor
                .chat_state_handle
                .replace_conversation(fixture.history.clone());
            fixture.actor.chat_state_handle.get_conversation().await;
            fixture.refresh_count.store(0, Ordering::SeqCst);
            let config = fixture
                .actor
                .assemble_sampler_config_without_refresh(&fixture.a)
                .await;
            let expected_surface = legacy_surface(&fixture.actor).await;
            let guard = TraceGuard::new(
                interleave.then(|| fixture.b.clone()),
                fixture.refresh_count.clone(),
            );
            let before = fixture.server_a.requests().len();
            let succeeded = run_sender(fixture, &case, two_pass).await;
            let trace = guard.take();
            if interleave && !two_pass {
                assert!(!succeeded);
                assert!(trace.inputs.is_none());
                assert_eq!(fixture.server_a.requests().len(), before);
                assert!(fixture.server_b.requests().is_empty());
                continue;
            }
            assert_eq!(
                succeeded,
                two_pass || !interleave,
                "the original binding must still own the install"
            );
            let inputs = trace
                .inputs
                .as_ref()
                .expect("U5 actual generator boundary reached");
            assert_eq!(
                (serde_json::to_value(&inputs.tools).unwrap(), &inputs.hosted),
                (
                    serde_json::to_value(&expected_surface.tools).unwrap(),
                    &expected_surface.hosted
                ),
                "U5 complete compaction surface equals the captured-row primary surface"
            );
            let without_new_mcp: Vec<_> = inputs
                .tools
                .iter()
                .filter(|spec| spec.name != "u5__lookup")
                .cloned()
                .collect();
            assert_eq!(
                serde_json::to_value(&without_new_mcp).unwrap(),
                serde_json::to_value(&surface.tools).unwrap()
            );
            let candidate_count = inputs
                .tools
                .iter()
                .filter(|spec| spec.name == "u5__lookup")
                .count();
            assert_eq!(
                candidate_count,
                usize::from(index > 0 && case.backend == ApiBackend::Messages)
            );
            assert_eq!(
                (inputs.token_kind, &inputs.token_input, inputs.tool_tokens),
                (
                    expected_surface.token_kind,
                    &expected_surface.token_input,
                    expected_surface.tokens
                ),
                "U5 compaction token accounting follows the captured native surface"
            );
            assert_inputs(fixture, &case, &trace, &expected_surface, &config, two_pass);
            assert!(
                fixture.server_b.requests().is_empty(),
                "U5 sender never selects the installed B transport"
            );
            let requests = fixture.server_a.requests();
            assert_eq!(requests.len(), before + if two_pass { 1 } else { 3 });
            let request = requests.last().unwrap();
            assert_eq!(
                request.path,
                if case.backend == ApiBackend::Messages {
                    "/v1/messages"
                } else if case.expected_engine == ExpectedEngine::Remote {
                    "/v1/responses/compact"
                } else {
                    "/v1/responses"
                }
            );
            assert_eq!(request.authorization.as_deref(), Some("Bearer u7-a-key"));
            assert_eq!(request.header("x-u7-row"), Some("a"));
            let body = request.body.as_ref().unwrap();
            assert_eq!(body["model"], fixture.a.config.model);
            let without_new_mcp = serde_json::Value::Array(
                body["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|tool| tool["name"] != "u5__lookup")
                    .cloned()
                    .collect(),
            );
            if let Some(expected) = &baseline_wire_tools {
                assert_eq!(
                    &without_new_mcp, expected,
                    "U5 the eligible MCP addition preserves every builtin and native declaration"
                );
            } else {
                baseline_wire_tools = Some(without_new_mcp);
            }
            assert_binding(
                &fixture
                    .actor
                    .chat_state_handle
                    .capture_transport_binding()
                    .await
                    .unwrap(),
                if interleave { &fixture.b } else { &fixture.a },
            );
        }
    }

    async fn exercise_candidate_rows(two_pass: bool) {
        for (backend, admitted) in [
            (ApiBackend::Messages, true),
            (ApiBackend::Messages, false),
            (ApiBackend::Responses, true),
            (ApiBackend::Responses, false),
        ] {
            for backend_search in [false, true] {
                exercise_candidate_surface(
                    Case {
                        backend: backend.clone(),
                        admitted,
                        session_token: false,
                        remote: false,
                        family: None,
                        expected_engine: ExpectedEngine::Local,
                    },
                    two_pass,
                    backend_search,
                )
                .await;
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn two_pass_candidates_do_not_change_builtin_surface() {
        const NAME: &str = "session::acp_session::compaction::binding_tests::two_pass_candidates_do_not_change_builtin_surface";
        if isolated(NAME) {
            return;
        }
        tokio::task::LocalSet::new()
            .run_until(exercise_candidate_rows(true))
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn full_compaction_candidates_do_not_change_builtin_surface() {
        const NAME: &str = "session::acp_session::compaction::binding_tests::full_compaction_candidates_do_not_change_builtin_surface";
        if isolated(NAME) {
            return;
        }
        tokio::task::LocalSet::new()
            .run_until(exercise_candidate_rows(false))
            .await;
    }

    async fn f10_primary_request(
        actor: &SessionActor,
    ) -> (ConversationRequest, RequestTransportBinding) {
        let (prepared, _) = actor.prepare_native_tool_candidates_timed().await;
        let projection = actor
            .bridge_projection_for_turn(
                Some(&prepared),
                None,
                super::super::child_tool_projection::ChildMessagingGrant::Ungranted,
            )
            .unwrap();
        let candidates = projection.candidates();
        let (mut request, binding) = actor
            .chat_state_handle
            .build_request_with_binding(
                candidates,
                None,
                false,
                None,
                "f10-conversation".into(),
                "f10-primary".into(),
            )
            .await
            .unwrap();
        actor
            .project_bound_bridge_declarations(&mut request, &binding, &projection)
            .unwrap();
        request.hosted_tools = actor.hosted_tools_for_turn();
        (request, binding)
    }

    async fn f10_primary_body(fixture: &Fixture) -> (ConversationRequest, serde_json::Value) {
        use futures_util::StreamExt;
        let actor = &fixture.actor;
        let (request, mut binding) = f10_primary_request(actor).await;
        let client = actor
            .prepare_chat_completion_from_binding(&mut binding, false)
            .await
            .unwrap();
        match binding.config.api_backend {
            ApiBackend::Messages => {
                let (mut stream, _) = client
                    .conversation_stream_messages(request.clone())
                    .await
                    .unwrap();
                while let Some(event) = stream.next().await {
                    event.unwrap();
                }
            }
            ApiBackend::Responses => {
                let (mut stream, _, _) = client
                    .conversation_stream_responses(request.clone(), &mut None)
                    .await
                    .unwrap();
                while let Some(event) = stream.next().await {
                    event.unwrap();
                }
            }
            backend => panic!("unexpected F10 test backend: {backend:?}"),
        }
        let body = fixture
            .server_a
            .requests()
            .last()
            .unwrap()
            .body
            .clone()
            .unwrap();
        (request, body)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn f10_compaction_and_next_primary_use_bound_native_surface() {
        const NAME: &str = "session::acp_session::compaction::binding_tests::f10_compaction_and_next_primary_use_bound_native_surface";
        if isolated(NAME) {
            return;
        }
        tokio::task::LocalSet::new().run_until(async {
            for (backend, admitted, remote, two_pass) in [
                (ApiBackend::Messages, true, false, false),
                (ApiBackend::Messages, true, false, true),
                (ApiBackend::Messages, false, false, false),
                (ApiBackend::Responses, true, false, false),
                (ApiBackend::Responses, true, true, false),
                (ApiBackend::Responses, false, true, false),
            ] {
                let case = Case {
                    backend: backend.clone(), admitted, session_token: false, remote,
                    family: remote.then_some("codex"),
                    expected_engine: if remote { ExpectedEngine::Remote } else { ExpectedEngine::Local },
                };
                let mut fixture = fixture(&case).await;
                register_compaction_candidate(&fixture.actor).await;
                fixture.a.config.max_completion_tokens = Some(24_000);
                fixture.actor.chat_state_handle.install_transport_binding(fixture.a.clone()).await.unwrap();
                if backend == ApiBackend::Responses {
                    let loaded: Vec<ConversationItem> = serde_json::from_value(serde_json::json!([
                        {"type": "discovery", "item": {
                            "type": "tool_search_call", "id": "f10_search_item", "call_id": "f10_search",
                            "execution": "client", "status": "completed", "arguments": {"query": "lookup"}
                        }},
                        {"type": "discovery", "item": {
                            "type": "tool_search_output", "id": "f10_search_output", "call_id": "f10_search",
                            "execution": "client", "status": "completed", "tools": [{
                                "type": "function", "name": "u5__lookup", "description": "stub MCP tool",
                                "parameters": {"type": "object", "properties": {"query": {"type": "string"}},
                                    "required": ["query"], "additionalProperties": false}, "defer_loading": true
                            }]
                        }}
                    ])).unwrap();
                    fixture.history.splice(3..3, loaded);
                    fixture.actor.chat_state_handle.replace_conversation(fixture.history.clone());
                    fixture.actor.chat_state_handle.get_conversation().await;
                }
                let (primary, before) = f10_primary_body(&fixture).await;
                let guard = TraceGuard::new(None, fixture.refresh_count.clone());
                if remote {
                    fixture.server_a.enqueue_response("/v1/responses/compact", compact_success());
                }
                if two_pass {
                    assert!(fixture.actor.two_pass_sample(two_pass_history(&fixture.history)).await.is_some());
                } else {
                    fixture.actor.run_compact().await.unwrap();
                }
                let trace = guard.take();
                assert_eq!(trace.captured.len(), 1);
                assert_binding(&trace.captured[0], &fixture.a);
                assert!(fixture.server_b.requests().is_empty());
                let requests = fixture.server_a.requests();
                let compact = requests.last().unwrap().body.as_ref().unwrap();
                assert_eq!(compact["tools"], before["tools"], "F10 compact declares the primary native surface");
                let inputs = trace.inputs.as_ref().unwrap();
                assert_eq!(serde_json::to_value(&inputs.tools).unwrap(), serde_json::to_value(&primary.tools).unwrap());
                assert_eq!(primary.search_admission.unwrap().admitted(), admitted);
                if backend == ApiBackend::Messages && admitted {
                    let tools = compact["tools"].as_array().unwrap();
                    let mcp = tools.iter().find(|tool| tool["name"] == "u5__lookup").unwrap();
                    assert_eq!(mcp["defer_loading"], true);
                    assert!(tools.iter().any(|tool| tool["type"] == "tool_search_tool_bm25_20251119"));
                }
                if remote {
                    assert_eq!(trace.remote_request.as_ref().unwrap().search_admission, primary.search_admission);
                    assert_eq!(requests.last().unwrap().path, "/v1/responses/compact");
                    assert!(compact.get("max_output_tokens").is_none());
                    assert!(compact.get("tool_choice").is_none());
                    let input = compact["input"].as_array().unwrap();
                    let call = input.iter().position(|item| item["type"] == "tool_search_call").unwrap();
                    assert_eq!(input[call]["call_id"], "f10_search");
                    assert_eq!(input[call + 1]["type"], "tool_search_output");
                    assert_eq!(input[call + 1]["call_id"], "f10_search");
                }
                fixture.actor.chat_state_handle.install_transport_binding(fixture.a.clone()).await.unwrap();
                fixture.actor.chat_state_handle.push_user_message(ConversationItem::user("Re-search lookup and continue"));
                let (next, after) = f10_primary_body(&fixture).await;
                assert_eq!(next.search_admission, primary.search_admission);
                assert_eq!(after["tools"], before["tools"], "F10 next primary re-prepares native declarations");
            }
        }).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn f10_fork_compaction_uses_inherited_native_surface() {
        const NAME: &str = "session::acp_session::compaction::binding_tests::f10_fork_compaction_uses_inherited_native_surface";
        if isolated(NAME) {
            return;
        }
        tokio::task::LocalSet::new()
            .run_until(async {
                let case = Case {
                    backend: ApiBackend::Messages,
                    admitted: true,
                    session_token: false,
                    remote: false,
                    family: None,
                    expected_engine: ExpectedEngine::Local,
                };
                let mut fixture = fixture(&case).await;
                let (prepared, _) = fixture.actor.prepare_native_tool_candidates_timed().await;
                let inherited = fixture.actor.prepared_tool_bundle(&prepared);
                let actor = Arc::get_mut(&mut fixture.actor).unwrap();
                actor.startup_hints.is_subagent = true;
                actor.startup_hints.subagent_type = Some("explore".into());
                actor.forked_tool_override = Some(inherited);
                register_compaction_candidate(&fixture.actor).await;
                let (primary, before) = f10_primary_body(&fixture).await;
                assert!(!primary.tools.iter().any(|tool| tool.name == "u5__lookup"));
                assert!(
                    fixture
                        .actor
                        .two_pass_sample(two_pass_history(&fixture.history))
                        .await
                        .is_some()
                );
                let requests = fixture.server_a.requests();
                let compact = requests.last().unwrap().body.as_ref().unwrap();
                assert_eq!(
                    compact["tools"], before["tools"],
                    "F10 fork compaction must not expose post-snapshot tools"
                );
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn f10_lower_task_cap_finishes_through_local_compaction() {
        const NAME: &str = "session::acp_session::compaction::binding_tests::f10_lower_task_cap_finishes_through_local_compaction";
        if isolated(NAME) {
            return;
        }
        tokio::task::LocalSet::new()
            .run_until(async {
                let case = Case {
                    backend: ApiBackend::Responses,
                    admitted: true,
                    session_token: false,
                    remote: true,
                    family: Some("codex"),
                    expected_engine: ExpectedEngine::Local,
                };
                let mut fixture = fixture(&case).await;
                fixture.b.config.max_completion_tokens = Some(24_000);
                let guard = TraceGuard::new(None, fixture.refresh_count.clone());
                fixture.actor.run_compact().await.unwrap();
                let trace = guard.take();
                assert!(
                    trace.remote_request.is_none(),
                    "a lower cap uses the existing local fallback"
                );
                assert!(fixture.server_b.requests().is_empty());
                let requests = fixture.server_a.requests();
                assert_eq!(requests.len(), 3);
                let body = requests[0].body.as_ref().unwrap();
                assert_eq!(body["max_output_tokens"], 8192);
                assert!(
                    body["input"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .all(|item| item["type"] != "compaction_trigger")
                );
                assert!(
                    body["tools"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|tool| tool["type"] == "tool_search")
                );
                assert!(
                    fixture
                        .actor
                        .chat_state_handle
                        .get_conversation()
                        .await
                        .len()
                        >= 2
                );
            })
            .await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn pre_compact_hook_blocks_manual_compact_but_never_blocks_auto_compact() {
        const NAME: &str = "session::acp_session::compaction::binding_tests::pre_compact_hook_blocks_manual_compact_but_never_blocks_auto_compact";
        if isolated(NAME) {
            return;
        }
        tokio::task::LocalSet::new()
            .run_until(async {
                use std::os::unix::fs::PermissionsExt;
                use xai_grok_hooks::config::{HandlerType, HookProvenance, HookSpec};
                use xai_grok_hooks::discovery::HookRegistry;
                use xai_grok_hooks::event::HookEventName;

                let hook_dir = tempfile::tempdir().unwrap();
                let script = hook_dir.path().join("block_pre_compact.sh");
                std::fs::write(
                    &script,
                    "#!/bin/sh\necho 'deny manual compact' >&2\nexit 2\n",
                )
                .unwrap();
                std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

                let spec = HookSpec {
                    name: "deny-compact".into(),
                    event: HookEventName::PreCompact,
                    handler_type: HandlerType::Command,
                    configured_matcher: None,
                    matcher: None,
                    enabled: true,
                    command: Some(script.clone()),
                    command_raw: Some(script.to_string_lossy().into_owned()),
                    url: None,
                    url_raw: None,
                    timeout_ms: 5_000,
                    source_dir: hook_dir.path().to_path_buf(),
                    extra_env: std::collections::HashMap::new(),
                    layer: HookProvenance::default(),
                };
                let mut registry = HookRegistry::default();
                registry.append_specs(vec![spec]);
                let registry = Arc::new(registry);

                let case = Case {
                    backend: ApiBackend::Responses,
                    admitted: true,
                    session_token: false,
                    remote: true,
                    family: Some("codex"),
                    expected_engine: ExpectedEngine::Local,
                };
                let mut fixture = fixture(&case).await;
                fixture.b.config.max_completion_tokens = Some(24_000);
                Arc::get_mut(&mut fixture.actor)
                    .expect("fresh compaction fixture actor is uniquely owned")
                    .hook_resolved_workspace_root = hook_dir.path().to_string_lossy().into_owned();
                *fixture.actor.hook_registry.borrow_mut() = Some(registry);

                // Manual /compact must abort cleanly when the PreCompact hook blocks.
                let manual_err = fixture.actor.run_compact().await.unwrap_err();
                let manual_err_str = format!("{manual_err:?}");
                assert!(
                    manual_err_str.contains("deny-compact")
                        && manual_err_str.contains("deny manual compact"),
                    "manual /compact must surface PreCompact hook block: {manual_err_str}"
                );
                assert!(
                    fixture.server_a.requests().is_empty(),
                    "blocked manual /compact must not send a compaction request"
                );

                // Automatic compaction must ignore the PreCompact hook block and proceed.
                let _guard = TraceGuard::new(None, fixture.refresh_count.clone());
                fixture
                    .actor
                    .run_compact_inner(
                        fixture.actor.pin_compaction().await,
                        xai_grok_telemetry::events::CompactionTrigger::Auto,
                        false,
                    )
                    .await
                    .expect("auto compaction must never be deadlocked by a PreCompact hook block");
                assert_eq!(
                    fixture.server_a.requests().len(),
                    3,
                    "auto compaction must proceed to compact despite PreCompact exit 2"
                );
            })
            .await;
    }
}
