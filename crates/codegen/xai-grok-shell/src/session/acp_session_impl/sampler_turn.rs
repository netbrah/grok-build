//! Sampler-turn pipeline for `SessionActor`: tool definitions, model auth facts/gates and retry, and sampler config reconstruction.
//! It also covers sampling-failure recovery and per-response usage recording.

use super::*;
use crate::session::persistence::{PersistedAgent, PersistenceMsg};
use xai_grok_login::backend::{ActiveAuthBackend, AuthBackend};
use xai_grok_telemetry::region;
use xai_grok_telemetry::region::Parent;

/// Session-token refresh is permitted only for the authority that opened
/// this turn. No credential bytes or user identifiers appear in Debug.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct AccountScope {
    user_id: String,
    principal: Option<String>,
    principal_type: Option<String>,
    client_id: Option<String>,
    team: Option<String>,
    organization: Option<String>,
    issuer: Option<String>,
}

impl From<&xai_grok_login::GrokAuth> for AccountScope {
    fn from(auth: &xai_grok_login::GrokAuth) -> Self {
        Self {
            user_id: auth.user_id.clone(),
            principal: auth.principal_id.clone(),
            principal_type: auth.principal_type.clone(),
            client_id: auth.oidc_client_id.clone(),
            team: auth.team_id.clone(),
            organization: auth.organization_id.clone(),
            issuer: auth.oidc_issuer.clone(),
        }
    }
}

pub(super) struct TurnBearer {
    pub(super) manager: Arc<AuthManager>,
    pub(super) scope: Option<AccountScope>,
}

impl std::fmt::Debug for TurnBearer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TurnBearer")
    }
}

impl xai_grok_sampler::BearerResolver for TurnBearer {
    fn is_session_token(&self) -> bool {
        true
    }

    fn replay_account_scope(&self) -> Option<String> {
        let account = self.scope.as_ref()?;
        if account.user_id.is_empty() && account.principal.as_deref().is_none_or(str::is_empty) {
            return None;
        }
        // Use a fixed, unambiguous tuple of identity fields. A credential
        // refresh must never affect the replay scope or enter the digest.
        let identity = serde_json::to_vec(&(
            &account.user_id,
            &account.principal_type,
            &account.principal,
            &account.team,
            &account.organization,
            &account.issuer,
            &account.client_id,
        )).ok()?;
        Some(format!("account-v1:{}", blake3::hash(&identity).to_hex()))
    }

    fn current_bearer(&self) -> Option<String> {
        if !ActiveAuthBackend::default().is_xai_authority() {
            return None;
        }
        let auth = self.manager.current_wire_valid()?;
        (self.scope.as_ref() == Some(&AccountScope::from(&auth))).then_some(auth.key)
    }

    fn prepare_for_send(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            xai_grok_login::credential_provider::WireValidBearerResolver::shared(self.manager.clone())
                .prepare_for_send().await;
        })
    }
}

impl SessionActor {
    pub(super) fn session_account_scope(&self) -> Option<AccountScope> {
        self.auth_manager.as_ref()?.current_or_expired().as_ref().map(AccountScope::from)
    }

    pub(super) fn check_turn_account(&self) -> Result<(), acp::Error> {
        if self.switches.turn.borrow().as_ref().is_some_and(|turn|
            turn.route.provider.allows_session(&turn.snapshot.binding.config.base_url)
                && (turn.auth_gate.active()
                    || turn.snapshot.binding.credentials.auth_type == xai_chat_state::AuthType::SessionToken)
                && self.session_account_scope() != turn.account)
        {
            return Err(acp::Error::internal_error().data("session account changed during turn"));
        }
        Ok(())
    }
}

const CLASSIFIER_REQUEST_TOKEN_RESERVE: u64 = 16_384;

fn classifier_request_fits_context(input_tokens: u64, context_window: u64) -> bool {
    input_tokens <= context_window.saturating_sub(CLASSIFIER_REQUEST_TOKEN_RESERVE)
}

/// Fail-closed row used when transport capture misses. `responses_dialect` stays
/// `None` (ineligible). A catalog family on the empty model id must not fill it.
pub(super) fn uncaptured_transport_sampling_config(
    models_manager: &crate::agent::remote_config::ModelsManager,
) -> xai_grok_sampling_types::SamplingConfig {
    xai_grok_sampling_types::SamplingConfig {
        base_url: String::new(),
        mtls_cert_dir: None,
        model: String::new(),
        max_completion_tokens: None,
        temperature: None,
        top_p: None,
        max_retries: None,
        rate_limit_retry_threshold: None,
        api_backend: Default::default(),
        extra_headers: Default::default(),
        conversation_group_id: None,
        query_params: Default::default(),
        env_http_headers: Default::default(),
        context_window: std::num::NonZeroU64::new(256_000).expect("window"),
        max_request_bytes: None,
        reasoning_effort: None,
        reasoning_summary: None,
        ultra_wire_effort: None,
        stream_tool_calls: None,
        cache_ttl: None,
        thinking_replay: None,
        top_k: None,
        stop_sequences: None,
        disable_parallel_tool_use: None,
        tool_cache_breakpoint: None,
        // apex-waj.35: the row this fallback names is the empty id above, so the flag is
        // read for that id — `model_supports_search_tool` answers false for any id that
        // is not a catalog row (the un-admitted route), and it stays a derivation rather
        // than a literal if a row is ever keyed on an empty model.
        supports_search_tool: models_manager.model_supports_search_tool(""),
        tool_search: models_manager.model_tool_search(""),
        tool_search_variants: None,
        server_tools: None,
        mcp_servers: None,
        mcp_toolset_server: None,
        responses_dialect: None,
    }
}

/// Per-prompt cap on the Length tool-call salvage streak. Matches the agent implementation's `MAX_RETRY_ITERATIONS`.
pub(super) const MAX_OUTPUT_TOKEN_LIMIT_RETRIES: u32 = 5;

/// Resubmits per sampling step: automates the manual "Continue" that revives dead sessions.
pub(super) const MAX_TRANSIENT_TURN_RETRIES: u32 = 3;

/// Cumulative resubmit cap for the whole prompt.
/// Long agentic prompts re-earn the per-step budget every successful sample, so without this a partial outage multiplies retries by round count.
/// Auto-recovery, stop-hook continuations, and the goal loop re-enter `process_conversation_turn` within one prompt and would reset a local.
pub(super) const MAX_TRANSIENT_RETRIES_PER_PROMPT: u32 = 10;

/// Floor of the per-episode wall clock; `transient_retry_window` is the effective bound.
pub(super) const TRANSIENT_RETRY_WINDOW_FLOOR: std::time::Duration =
    std::time::Duration::from_secs(10 * 60);

/// Checked at each failure; a stalled retry burns a detector cycle, so `2 * idle_timeout` keeps at least two admissible.
pub(super) fn transient_retry_window(idle_timeout: std::time::Duration) -> std::time::Duration {
    TRANSIENT_RETRY_WINDOW_FLOOR.max(idle_timeout.saturating_mul(2))
}

/// Turn-loop retry state for the transient arm.
/// The window is evaluated at failure time (`tokio::time::Instant` so paused-clock tests can drive it).
#[derive(Clone, Copy, Debug)]
pub(crate) struct TransientRetryState {
    /// Resubmits used this sampling step (resets on success/compaction).
    pub(crate) step_attempts: u32,
    /// Resubmits used across the whole prompt (never resets mid-prompt).
    pub(crate) prompt_attempts: u32,
    /// First transient failure of the current recovery episode (`None` until one happens; cleared on success).
    pub(crate) episode_start: Option<tokio::time::Instant>,
    pub(crate) enabled: bool,
}

/// Ceiling shown to the user (`Retrying (N/M)`): attempts used this step plus whatever further attempts both remaining budgets allow.
pub(super) fn transient_display_ceiling(step_attempts: u32, prompt_attempts: u32) -> u32 {
    step_attempts
        + MAX_TRANSIENT_TURN_RETRIES
            .saturating_sub(step_attempts)
            .min(MAX_TRANSIENT_RETRIES_PER_PROMPT.saturating_sub(prompt_attempts))
}

impl TransientRetryState {
    fn budget_remaining(&self, window: std::time::Duration) -> bool {
        self.step_attempts < MAX_TRANSIENT_TURN_RETRIES
            && self.prompt_attempts < MAX_TRANSIENT_RETRIES_PER_PROMPT
            && self.episode_start.is_none_or(|s| s.elapsed() < window)
    }
}

/// Slower than the sampler's ladder (already spent).
/// Jittered at the sleep site: idle timeouts skip the sampler's jitter and fire in lockstep.
pub(super) const TRANSIENT_TURN_RETRY_BACKOFF: [std::time::Duration; 3] = [
    std::time::Duration::from_secs(2),
    std::time::Duration::from_secs(10),
    std::time::Duration::from_secs(30),
];

const _: () = assert!(MAX_TRANSIENT_TURN_RETRIES as usize == TRANSIENT_TURN_RETRY_BACKOFF.len());

/// Delay before resubmit `attempts_used + 1`, clamped to the last rung.
pub(super) fn transient_backoff_delay(attempts_used: u32) -> std::time::Duration {
    TRANSIENT_TURN_RETRY_BACKOFF
        .get(attempts_used as usize)
        .or(TRANSIENT_TURN_RETRY_BACKOFF.last())
        .copied()
        .unwrap_or(std::time::Duration::from_secs(30))
}

/// Stream stalls (never retried internally), transport errors, retryable 5xx.
/// Vetoes mirror `is_retry_vetoed`. Status-less `Api` fails closed; other kinds keep their dedicated recovery or terminal path.
pub(super) fn transient_retry_eligible(error: &xai_grok_sampler::SamplingErrorInfo) -> bool {
    use xai_grok_sampler::SamplingErrorKind;
    if error.should_retry == Some(false)
        || error.error_code.as_ref().is_some_and(|code| {
            code.is_policy_refusal() || code.is_size_overflow()
        })
        || xai_grok_sampling_types::is_context_length_error(&error.message)
        // Deterministic rejection however the proxy wrapped it (400 or 500); the sampler's own classifier already stripped images and gave up
        || matches!(
            error.error_code,
            Some(xai_grok_sampling_types::ApiErrorCode::InvalidImage)
        )
    {
        return false;
    }
    match error.kind {
        SamplingErrorKind::IdleTimeout => true,
        SamplingErrorKind::Http => error.is_retryable,
        // The canonical retryable-status rule; 429 is excluded explicitly because it classifies as `RateLimited`
        SamplingErrorKind::Api => error.is_retryable && error.status_code.is_some_and(|status| {
            status != 429
                && reqwest::StatusCode::from_u16(status)
                    .is_ok_and(xai_grok_sampling_types::is_retryable_api_status)
        }),
        SamplingErrorKind::Auth
        | SamplingErrorKind::Serialization
        | SamplingErrorKind::RateLimited
        | SamplingErrorKind::EmptyResponse
        | SamplingErrorKind::MaxTokensTruncation
        | SamplingErrorKind::DoomLoopDetected
        // pause_turn is a dedicated typed terminal (apex-ayl.49 N1): deterministic,
        // never transient-retry-eligible (re-sending cannot change the control)
        | SamplingErrorKind::UnsupportedStopControl
        | SamplingErrorKind::IncompleteTurn => false,
    }
}

/// Injected once per Length tool-call salvage streak so the model knows its output was cut mid-turn.
/// The text-continuation path injects `length_salvage::LENGTH_CONTINUE_REMINDER_BODY` instead.
pub(super) const OUTPUT_TOKEN_LIMIT_REMINDER: &str = "Your response was cut off because it exceeded the output token limit. \
     Please break your work into smaller pieces. Continue from where you left off.";

/// Consecutive Length-salvaged tool-call samples within one prompt.
/// Each salvage grows the context, so under a hard window cap an unbounded streak could loop forever once compaction stops freeing room.
/// Past the cap the turn fails like it did before salvage existed.
#[derive(Default)]
pub(super) struct LengthSalvageStreak {
    consecutive: u32,
}

/// What the turn loop does with a completed sample, per the salvage streak.
#[derive(Debug)]
pub(super) enum LengthSalvageAction {
    /// Not a Length-salvaged tool-call sample; the streak resets.
    NotSalvage,
    /// Execute the salvaged calls.
    /// `inject_reminder` is set on the first salvage of a streak (the reminder stays in context afterwards).
    Proceed { inject_reminder: bool },
    /// The streak exceeded [`MAX_OUTPUT_TOKEN_LIMIT_RETRIES`]; fail the turn.
    Exhausted,
}

impl LengthSalvageStreak {
    pub(super) fn on_sample(&mut self, length_with_tool_calls: bool) -> LengthSalvageAction {
        if !length_with_tool_calls {
            self.consecutive = 0;
            return LengthSalvageAction::NotSalvage;
        }
        self.consecutive += 1;
        if self.consecutive > MAX_OUTPUT_TOKEN_LIMIT_RETRIES {
            LengthSalvageAction::Exhausted
        } else {
            LengthSalvageAction::Proceed {
                inject_reminder: self.consecutive == 1,
            }
        }
    }
}

/// 403 is deliberately excluded because it means "authenticated but forbidden" (content-safety blocks, ZDR-gated requests, remote settings gates).
/// String fallbacks remain for tools that report auth failures without going through the structured `HttpFailure` path.
/// Examples: JSON-only `invalid_token` payloads, BYOK key-validation messages.
pub(super) fn is_auth_tool_error(err: &xai_tool_runtime::ToolError) -> bool {
    // When the error carries a structured HTTP status code in details, trust it as the authoritative signal
    // This replaces the legacy `HttpFailure { status, .. }` variant matching.
    if let Some(details) = &err.details
        && let Some(status) = details
            .get(HTTP_STATUS_DETAILS_KEY)
            .and_then(|s| s.as_u64())
    {
        return status == 401;
    }
    // String fallback for errors without structured status (e.g. BYOK key-validation messages, OAuth `invalid_token` payloads).
    let lower = err.to_string().to_ascii_lowercase();
    lower.contains("unauthorized")
        || lower.contains("invalid api key")
        || lower.contains("invalid_token")
}

/// Gate inputs bundled with the composed decision so the 401-recovery log can report the components.
#[derive(Clone, Copy)]
pub(super) struct SessionTokenAuthGate {
    is_session_based: bool,
    model_byok: crate::agent::auth_method::ModelByok,
    /// Whether the request targets a first-party host.
    /// Lets an `Unknown` BYOK status still refresh against cli-chat-proxy / `*.x.ai` without risking a session-token leak to a third-party BYOK endpoint.
    endpoint_is_first_party: bool,
}

impl SessionTokenAuthGate {
    /// Single place `is_session_based` / `endpoint_is_first_party` are derived, so all call sites assemble the gate identically.
    fn new(
        auth_method_id: Option<&acp::AuthMethodId>,
        model_byok: crate::agent::auth_method::ModelByok,
        base_url: &str,
    ) -> Self {
        Self {
            // `None` (pre-`authenticate`) classifies as non-session-based, so the gate stays inactive until a method is selected
            is_session_based: auth_method_id
                .is_some_and(crate::agent::auth_method::is_session_based_method),
            model_byok,
            endpoint_is_first_party: crate::util::is_xai_api_bearer_url(base_url),
        }
    }

    fn active(self) -> bool {
        crate::agent::auth_method::session_token_auth_gate(
            self.is_session_based,
            self.model_byok,
            self.endpoint_is_first_party,
        )
    }
}

/// Run a tool call; on an auth-shaped failure, attempt recovery via `AuthManager` and one retry.
/// When `shared_recovery` is `Some`, concurrent 401s in the same batch deduplicate via `OnceCell::get_or_init`.
pub(super) async fn call_with_auth_retry<F, Fut>(
    auth_manager: Option<&std::sync::Arc<xai_grok_login::AuthManager>>,
    shared_recovery: Option<&tokio::sync::OnceCell<bool>>,
    tool_name: &str,
    mut call: F,
) -> Result<xai_grok_tools::types::output::ToolRunResult, xai_tool_runtime::ToolError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<
            Output = Result<
                xai_grok_tools::types::output::ToolRunResult,
                xai_tool_runtime::ToolError,
            >,
        >,
{
    let result = call().await;
    let Err(ref err) = result else { return result };
    if !is_auth_tool_error(err) {
        return result;
    }
    let Some(am) = auth_manager else {
        return result;
    };
    // Tool-call 401s show up as tool errors, not the ReAuthRequired banner
    let src = xai_grok_login::recovery::RecoverySource::Background;
    let recovered = match shared_recovery {
        Some(cell) => *cell.get_or_init(|| am.try_recover_unauthorized(src)).await,
        None => am.try_recover_unauthorized(src).await,
    };
    if recovered {
        tracing::info!(
            tool = tool_name,
            "auth recovery: tool 401, recovered, retrying"
        );
        call().await
    } else {
        tracing::warn!(tool = tool_name, "auth recovery: tool 401, refresh failed");
        xai_grok_telemetry::unified_log::warn(
            "auth recovery: tool 401, refresh failed",
            None,
            Some(serde_json::json!({ "tool": tool_name })),
        );
        result
    }
}

const STREAM_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StreamDrainOutcome {
    Acknowledged,
    TimedOut,
    Revoked,
}

async fn stream_drain_outcome(rx: tokio::sync::oneshot::Receiver<()>) -> StreamDrainOutcome {
    match tokio::time::timeout(STREAM_DRAIN_TIMEOUT, rx).await {
        Ok(Ok(())) => StreamDrainOutcome::Acknowledged,
        Ok(Err(_)) => StreamDrainOutcome::Revoked,
        Err(_) => StreamDrainOutcome::TimedOut,
    }
}

fn error_after_stream_drain(
    outcome: StreamDrainOutcome,
    original: xai_grok_sampler::SamplingErrorInfo,
) -> xai_grok_sampler::SamplingErrorInfo {
    if outcome == StreamDrainOutcome::Revoked {
        revoked_sampling_info()
    } else {
        original
    }
}

fn revoked_sampling_info() -> xai_grok_sampler::SamplingErrorInfo {
    xai_grok_sampler::SamplingErrorInfo {
        kind: xai_grok_sampler::SamplingErrorKind::Api,
        status_code: None,
        message: "sampling result revoked by turn cancellation or rewind".to_string(),
        is_retryable: false,
        retry_after_secs: None,
        should_retry: None,
        error_code: None,
        model_metadata: None,
        empty_response_context: None,
        doom_loop_triggers: None,
        doom_loop_aborted_at_chunk: None,
        credential: xai_grok_sampling_types::SentCredential::Unknown,
    }
}

#[cfg(test)]
thread_local! {
    static BYOK_WRITE_PROBE: std::cell::RefCell<Option<xai_chat_state::RequestTransportBinding>> = const { std::cell::RefCell::new(None) };
}
pub(super) struct PreparedTurnTools {
    pub(super) builtin_defs: Vec<ToolDefinition>,
    pub(super) mcp_specs: Vec<ToolSpec>,
    pub(super) inventory: child_tool_projection::ToolIdentityInventory,
    pub(super) builtin_coordinates: Vec<usize>,
    pub(super) mcp_coordinates: Vec<usize>,
    native_inputs: Option<
        std::sync::Arc<
            xai_grok_sampling_types::conversation::native_search_history::NativeEligibleInputs,
        >,
    >,
    messages_variant: Option<Box<Self>>,
}

impl PreparedTurnTools {
    pub(super) fn for_backend(&self, backend: &xai_grok_sampling_types::ApiBackend) -> &Self {
        if *backend == xai_grok_sampling_types::ApiBackend::Messages {
            self.messages_variant.as_deref().unwrap_or(self)
        } else {
            self
        }
    }
}

pub(super) struct PrimaryNativeReceipt {
    lease: xai_grok_sampling_types::conversation::native_search_history::NativeCaptureLease,
    phase: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BridgeDeclarationSource {
    Prepared,
    Fork,
}

#[derive(Clone)]
pub(super) struct BridgeDeclarationProjection {
    pub(super) bundle: ToolSpecBundle,
    pub(super) mcp_membership: std::collections::BTreeSet<String>,
    appended: Vec<ToolSpec>,
    appended_native_entries: Vec<
        Option<xai_grok_sampling_types::conversation::native_search_history::NativeEligibleEntry>,
    >,
    source: BridgeDeclarationSource,
    /// MCP tool-list generation copied from the session. `0` means unstamped.
    catalog_generation: u64,
}

/// A Responses request on a Codex-dialect `server` row that carries namespaced (C3)
/// members: the bridge (`search_tool`/`use_tool`) is withheld from the wire.
pub(super) fn bridge_withhold_eligible(
    request: &ConversationRequest,
    backend: &xai_grok_sampling_types::ApiBackend,
) -> bool {
    *backend == xai_grok_sampling_types::ApiBackend::Responses
        && request.mcp_namespace_defer_eligible()
        && request.tools.iter().any(|tool| tool.namespace.is_some())
}

impl BridgeDeclarationProjection {
    pub(super) fn prepared(
        bundle: ToolSpecBundle,
        mcp_membership: std::collections::BTreeSet<String>,
    ) -> Self {
        Self {
            bundle,
            mcp_membership,
            appended: Vec::new(),
            appended_native_entries: Vec::new(),
            source: BridgeDeclarationSource::Prepared,
            catalog_generation: 0,
        }
    }

    pub(super) fn fork(bundle: ToolSpecBundle) -> Self {
        Self {
            bundle,
            mcp_membership: std::collections::BTreeSet::new(),
            appended: Vec::new(),
            appended_native_entries: Vec::new(),
            source: BridgeDeclarationSource::Fork,
            catalog_generation: 0,
        }
    }

    #[must_use]
    pub(super) fn with_catalog_generation(mut self, generation: u64) -> Self {
        self.catalog_generation = generation;
        self
    }

    pub(super) fn append_structured_output(&mut self, schema: serde_json::Value) {
        let declaration = ToolSpec {
            name: "StructuredOutput".to_string(),
            description: Some(
                "Return your final answer as JSON matching the required schema. \
                 Call this exactly once, at the end."
                    .to_string(),
            ),
            parameters: schema,
            exposure: xai_grok_sampling_types::ToolExposure::default(),

            namespace: None,
        };
        let entry = Self::checked_native_entry(
            self.bundle.specs.len() + self.appended.len(),
            xai_grok_sampling_types::conversation::native_search_history::NativeNamespaceKind::GrokBuild,
            "grok_build".to_string(),
            "StructuredOutput".to_string(),
            declaration.clone(),
        );
        self.appended.push(declaration);
        self.appended_native_entries.push(entry.ok());
    }

    fn checked_native_entry(
        position: usize,
        kind: xai_grok_sampling_types::conversation::native_search_history::NativeNamespaceKind,
        qualified_namespace: String,
        child_name: String,
        declaration: ToolSpec,
    ) -> Result<
        xai_grok_sampling_types::conversation::native_search_history::NativeEligibleEntry,
        xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
    > {
        use sha2::{Digest, Sha256};
        use xai_grok_sampling_types::conversation::native_search_history::{
            NATIVE_SOURCE_BYTES, NativeEligibleEntry, encode_native,
        };
        let schema = encode_native(&declaration.parameters, NATIVE_SOURCE_BYTES)?;
        let schema_digest = format!("{:x}", Sha256::digest(&schema));
        NativeEligibleEntry::checked(
            position,
            kind,
            qualified_namespace,
            child_name,
            declaration,
            schema.into(),
            schema_digest,
        )
    }

    pub(super) fn candidates(&self) -> xai_chat_state::NativeToolCandidates {
        let candidates = self
            .candidates_for_bundle(&self.bundle)
            .with_catalog_generation(self.catalog_generation);
        if let Some(variant) = &self.bundle.messages_variant {
            candidates.with_messages_variant(
                self.candidates_for_bundle(variant)
                    .with_catalog_generation(self.catalog_generation),
            )
        } else {
            candidates
        }
    }

    fn candidates_for_bundle(
        &self,
        bundle: &ToolSpecBundle,
    ) -> xai_chat_state::NativeToolCandidates {
        let specs: Vec<_> = bundle.specs.iter().chain(&self.appended).cloned().collect();
        let native_inputs = if self.appended_native_entries.is_empty() {
            bundle.native_inputs.clone()
        } else {
            (|| {
                let mut entries = match &bundle.native_inputs {
                    Some(inputs) if inputs.matches_specs(&bundle.specs) => {
                        inputs.entries().to_vec()
                    }
                    None if bundle.specs.is_empty() && bundle.has_valid_identity() => Vec::new(),
                    _ => return None,
                };
                for entry in &self.appended_native_entries {
                    entries.push(entry.clone()?);
                }
                xai_grok_sampling_types::conversation::native_search_history::NativeEligibleInputs::checked(entries, specs.len())
                    .ok()
                    .map(std::sync::Arc::new)
            })()
        };
        xai_chat_state::NativeToolCandidates::with_mcp_membership(
            specs,
            self.mcp_membership.clone(),
        )
        .with_native_inputs(native_inputs)
    }
}

impl SessionActor {
    /// Test entry for site 3 over a request that carries its own history in
    /// `items`. Production callers derive the stored mode against the actor's
    /// history and call [`Self::project_bound_bridge_declarations_stored`]
    /// (n9): compaction builds a request with no items.
    #[cfg(test)]
    pub(super) fn project_bound_bridge_declarations(
        &self,
        request: &mut ConversationRequest,
        binding: &xai_chat_state::RequestTransportBinding,
        projection: &BridgeDeclarationProjection,
    ) -> Result<(), crate::sampling::error::SamplingError> {
        let stored = super::switch_projection::vote_native_history(
            &binding.config.api_backend,
            binding.config.supports_search_tool,
            &request.tools,
            |spec| spec.name.as_str(),
        )
        .settle(&request.items);
        self.project_bound_bridge_declarations_stored(request, binding, projection, stored)
    }

    /// Site 3 branches on the stored per-turn mode, not a fresh vote over
    /// `request.tools` (apex-harness ruling 4).
    pub(super) fn project_bound_bridge_declarations_stored(
        &self,
        request: &mut ConversationRequest,
        binding: &xai_chat_state::RequestTransportBinding,
        projection: &BridgeDeclarationProjection,
        stored: xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement,
    ) -> Result<(), crate::sampling::error::SamplingError> {
        self.project_bridge_declarations(
            request,
            &binding.config.api_backend,
            binding.config.supports_search_tool,
            projection,
            stored,
        )
    }

    /// Site-3-only projection for auxiliary calls that retain the bridge
    /// declarations (Messages, ChatCompletions, un-admitted Responses).
    pub(super) fn project_auxiliary_site3_only(
        &self,
        request: &mut ConversationRequest,
        backend: &xai_grok_sampling_types::ApiBackend,
        stored: xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement,
    ) -> Result<(), crate::sampling::error::SamplingError> {
        let admitted = request
            .search_admission
            .is_some_and(xai_grok_sampling_types::SearchAdmission::admitted);
        // Selected is the only mode that projects history groups. Inactive
        // production turns keep the declaration filter below and do not rewrite
        // stored discovery. Site 3 branches directly on the stored mode; keep
        // still comes from the request admission.
        if stored
            == xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::Selected
        {
            #[cfg(test)]
            super::switch_projection::observe_site3(
                stored,
                xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::Selected,
            );
            // Responses keeps client tool_search discovery. Admitted Messages
            // keeps server_tool_use discovery. Rewriting either after the
            // bound build seals the send mapping makes the commit see a
            // different history and refuse StaleHistory.
            let keep_discovery = admitted
                && matches!(
                    *backend,
                    xai_grok_sampling_types::ApiBackend::Responses
                        | xai_grok_sampling_types::ApiBackend::Messages
                );
            // Under Selected, keep is true once step 3 has passed, so this arm
            // does not rewrite. Reaching it is the step-4 defect path. A test
            // that forces the mode with HISTORY_S3_TEST_REQUIREMENT still
            // exercises the historical projection (B4: a sealed preparation is
            // not rewritten).
            if !keep_discovery {
                if !super::switch_projection::history_s3_forced() {
                    super::switch_projection::log_native_history_defect(
                        "native history defect: Selected turn reached project_absent_bridge_group",
                    );
                    return Err(crate::sampling::error::SamplingError::InvalidConfiguration(
                        "native history defect: Selected turn reached project_absent_bridge_group",
                    ));
                }
                if request.native_bound_preparation.is_none() {
                    project_absent_bridge_group(request)?;
                }
            }
        } else {
            #[cfg(test)]
            super::switch_projection::observe_site3(
                stored,
                xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::Inactive,
            );
        }
        Ok(())
    }

    pub(super) fn project_bridge_declarations(
        &self,
        request: &mut ConversationRequest,
        backend: &xai_grok_sampling_types::ApiBackend,
        supports_search_tool: bool,
        projection: &BridgeDeclarationProjection,
        stored: xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement,
    ) -> Result<(), crate::sampling::error::SamplingError> {
        self.project_auxiliary_site3_only(request, backend, stored)?;
        if request.tool_search != xai_grok_sampling_types::ToolSearchMode::Server {
            // The send projection chooses native vs ordinary search. Preserve
            // its client carrier, including after a rejected Messages beta.
            return Ok(());
        }
        let admitted = request
            .search_admission
            .is_some_and(xai_grok_sampling_types::SearchAdmission::admitted);
        if *backend == xai_grok_sampling_types::ApiBackend::ChatCompletions && admitted {
            tracing::debug!(
                "Chat Completions native admission is unsupported; bridge declarations retained"
            );
        }
        let eligible_withhold = bridge_withhold_eligible(request, backend);
        if !eligible_withhold
            && (!admitted
                || !matches!(
                    backend,
                    xai_grok_sampling_types::ApiBackend::Responses
                        | xai_grok_sampling_types::ApiBackend::Messages
                        | xai_grok_sampling_types::ApiBackend::Interactions
                )
                || (*backend == xai_grok_sampling_types::ApiBackend::Messages
                    && !request.tools.iter().any(|tool| {
                        tool.exposure == xai_grok_sampling_types::ToolExposure::Deferred
                    })))
        {
            return Ok(());
        }
        let invalid_identity = || {
            crate::sampling::error::SamplingError::InvalidConfiguration(match projection.source {
                BridgeDeclarationSource::Prepared => {
                    "prepared bridge identity is unavailable or mismatched"
                }
                BridgeDeclarationSource::Fork => {
                    "fork bridge identity is unavailable or mismatched"
                }
            })
        };
        let bundle = projection.bundle.for_backend(backend);
        if !bundle.has_valid_identity() {
            return Err(invalid_identity());
        }
        let companion = bundle.companion.as_ref().ok_or_else(invalid_identity)?;
        // PR36-1: the turn build drops search_tool and use_tool from every
        // Messages row with supports_search_tool (turn.rs `without_names`).
        // An attached MCP server registers both, so the identity check expects
        // the same omission. A name the request still declares is checked.
        let dropped_by_build = |name: &str| {
            *backend == xai_grok_sampling_types::ApiBackend::Messages
                && supports_search_tool
                && ["search_tool", "use_tool"].contains(&name)
                && !request.tools.iter().any(|tool| tool.name == name)
        };
        // Selection reads only these captured row fields; preparation owns all schemas and identities.
        // Name-budget and namespace-collision drops shrink this list. Kinds follow it,
        // so a dropped member is not an identity mismatch.
        let mut expected =
            projection
                .candidates()
                .select_for_row(&xai_grok_sampling_types::SamplingConfig {
                    api_backend: backend.clone(),
                    supports_search_tool: admitted,
                    tool_search: request.tool_search,
                    responses_dialect: request.responses_dialect,
                    ..Default::default()
                });
        expected.retain(|spec| !dropped_by_build(&spec.name));
        let kind_for = |name: &str| {
            bundle
                .specs
                .iter()
                .zip(&companion.coordinates)
                .find(|(spec, _)| spec.name == name)
                .and_then(|(_, coordinate)| {
                    companion.inventory.get(*coordinate).map(|entry| entry.2)
                })
        };
        let selected: Vec<_> = expected.iter().map(|spec| kind_for(&spec.name)).collect();
        if request.tools.len() != selected.len()
            || request.tools.len() != expected.len()
            || request
                .tools
                .iter()
                .zip(&expected)
                .any(|(actual, expected)| {
                    actual.name != expected.name
                        || actual.description != expected.description
                        || actual.parameters != expected.parameters
                        || actual.exposure != expected.exposure
                        || actual.namespace != expected.namespace
                })
        {
            return Err(invalid_identity());
        }
        let is_bridge = |kind| {
            matches!(
                kind,
                Some(
                    xai_grok_tools::types::tool::ToolKind::SearchTool
                        | xai_grok_tools::types::tool::ToolKind::UseTool
                )
            )
        };
        if *backend == xai_grok_sampling_types::ApiBackend::Messages
            && !request.tools.iter().zip(&selected).any(|(tool, kind)| {
                tool.exposure == xai_grok_sampling_types::ToolExposure::Deferred
                    && !is_bridge(*kind)
            })
        {
            return Ok(());
        }
        let mut position = 0;
        let mut positions = Vec::new();
        request.tools.retain(|_| {
            let bridge = is_bridge(*selected.get(position).expect("selected kind per tool"));
            position += 1;
            if !bridge {
                positions.push(position - 1);
            }
            !bridge
        });
        request.native_eligible_inputs = request
            .native_eligible_inputs
            .take()
            .and_then(|inputs| inputs.select(&positions, &request.tools).ok())
            .map(std::sync::Arc::new);
        Ok(())
    }
}

/// Bridge-absent Selected history. A query-bearing summary is not neutral F.
/// A real discovery group becomes one neutral sentence and drops the query.
fn project_absent_bridge_group(
    request: &mut ConversationRequest,
) -> Result<(), crate::sampling::error::SamplingError> {
    let query_summary = request.items.iter().any(|item| {
        matches!(
            item,
            ConversationItem::Assistant(assistant)
                if assistant.content.contains("[tool_search]")
        )
    });
    let discovery = request.items.iter().find_map(|item| match item {
        ConversationItem::Discovery { item } => Some(item.raw().clone()),
        _ => None,
    });
    if query_summary && discovery.is_none() {
        return Err(crate::sampling::error::SamplingError::InvalidConfiguration(
            "bridge-absent query-bearing summary is rejected as F",
        ));
    }
    let Some(raw) = discovery else {
        return Ok(());
    };
    let neutral =
        xai_grok_sampling_types::conversation::projection::send_only_neutral_text(&raw);
    let mut projected = Vec::with_capacity(request.items.len());
    let mut emitted = false;
    for item in std::mem::take(&mut request.items) {
        match item {
            ConversationItem::Discovery { .. } => {
                if !emitted {
                    projected.push(ConversationItem::assistant(neutral.clone()));
                    emitted = true;
                }
            }
            ConversationItem::Assistant(assistant)
                if assistant.content.contains("[tool_search]") =>
            {
                if !emitted {
                    projected.push(ConversationItem::assistant(neutral.clone()));
                    emitted = true;
                }
            }
            other => projected.push(other),
        }
    }
    request.items = projected;
    Ok(())
}

impl SessionActor {
    async fn wait_for_tool_preparation(&self) -> u64 {
        let mcp_wait_start = tokio::time::Instant::now();
        let full_wait = self.requires_full_mcp_wait();
        if (full_wait || matches!(self.mcp_strategy.get(), McpInitStrategy::Blocking))
            && !self.mcp_state.lock().await.is_initialized()
        {
            if full_wait {
                tracing::info!(
                    "delivery tools: waiting for MCP initialization before first prompt..."
                );
                self.wait_for_mcp_initialized_bounded_once().await;
            } else {
                self.wait_for_mcp_startup_grace().await;
            }
        }
        mcp_wait_start.elapsed().as_millis() as u64
    }

    pub(super) async fn prepare_native_tool_candidates_timed(&self) -> (PreparedTurnTools, u64) {
        let prep_span = region::Region::from_span(tracing::info_span!(
            "turn.tool_prep",
            mcp_wait_ms = tracing::field::Empty,
            total_prep_ms = tracing::field::Empty,
            tool_count = tracing::field::Empty,
        ));
        let prep_start = tokio::time::Instant::now();
        let mcp_wait_ms = self.wait_for_tool_preparation().await;
        let variants = self.turn_inventory().tool_definition_variants();
        let snapshot: Vec<_> = variants
            .iter()
            .map(|entry| (entry.definition.clone(), entry.namespace, entry.kind))
            .collect();
        let messages_snapshot: Vec<_> = variants
            .into_iter()
            .map(|entry| (entry.inline_mcp_definition, entry.namespace, entry.kind))
            .collect();
        #[cfg(test)]
        {
            let config = self.chat_state_handle.get_sampling_config().await;
            let traced = if config.is_some_and(|config| {
                config.api_backend == xai_grok_sampling_types::ApiBackend::Messages
            }) {
                &messages_snapshot
            } else {
                &snapshot
            };
            tests::after_native_candidate_snapshot(
                &traced
                    .iter()
                    .map(|(definition, namespace, _)| (definition.clone(), *namespace))
                    .collect::<Vec<_>>(),
            )
            .await;
        }
        let mut prepared = self.native_tools_from_inventory(snapshot.into());
        prepared.messages_variant = Some(Box::new(
            self.native_tools_from_inventory(messages_snapshot.into()),
        ));
        let tool_count =
            self.turn_base_tool_specs(&prepared.builtin_defs).len() + prepared.mcp_specs.len();
        prep_span.span().record("mcp_wait_ms", mcp_wait_ms as i64);
        prep_span
            .span()
            .record("total_prep_ms", prep_start.elapsed().as_millis() as i64);
        prep_span.span().record("tool_count", tool_count as i64);
        prep_span.close();
        (prepared, mcp_wait_ms)
    }

    pub(super) fn native_tools_from_inventory(
        &self,
        inventory: child_tool_projection::ToolIdentityInventory,
    ) -> PreparedTurnTools {
        use xai_grok_tools::types::tool::ToolNamespace;
        let native_inputs = if inventory.is_empty() {
            None
        } else {
            (|| {
                use xai_grok_sampling_types::conversation::native_search_history::{
                    NativeEligibleInputs, NativeNamespaceKind,
                };
                let mut entries = Vec::new();
                for (position, (definition, namespace, _)) in inventory.iter().enumerate() {
                    let kind = match namespace {
                        ToolNamespace::GrokBuild => NativeNamespaceKind::GrokBuild,
                        ToolNamespace::GrokBuildConcise => NativeNamespaceKind::GrokBuildConcise,
                        ToolNamespace::GrokBuildHashline => NativeNamespaceKind::GrokBuildHashline,
                        ToolNamespace::Codex => NativeNamespaceKind::Codex,
                        ToolNamespace::OpenCode => NativeNamespaceKind::OpenCode,
                        ToolNamespace::MCP => NativeNamespaceKind::Mcp,
                    };
                    let (qualified_namespace, child_name) = if *namespace == ToolNamespace::MCP {
                        let Some((_, server, child)) =
                            xai_grok_mcp::servers::parse_mcp_qualified_name(
                                &definition.function.name
                            )
                        else {
                            continue;
                        };
                        (server.to_owned(), child.to_owned())
                    } else {
                        let name = match namespace {
                            ToolNamespace::GrokBuild => "grok_build",
                            ToolNamespace::GrokBuildConcise => "grok_build_concise",
                            ToolNamespace::GrokBuildHashline => "grok_build_hashline",
                            ToolNamespace::Codex => "codex",
                            ToolNamespace::OpenCode => "opencode",
                            ToolNamespace::MCP => unreachable!(),
                        };
                        (name.to_owned(), definition.function.name.clone())
                    };
                    entries.push(BridgeDeclarationProjection::checked_native_entry(
                        position,
                        kind,
                        qualified_namespace,
                        child_name,
                        ToolSpec::from(definition.clone()),
                    )?);
                }
                NativeEligibleInputs::checked(entries, inventory.len()).map(std::sync::Arc::new)
            })()
            .map_err(
                |reason:
                    xai_grok_sampling_types::conversation::native_search_history::
                        NativeUnavailable| {
                    tracing::debug!(?reason, "native eligible snapshot unavailable");
                }
            )
            .ok()
        };

        let plan_active = self.plan_mode.lock().is_active();
        let (builtin_entries, mcp_entries): (Vec<_>, Vec<_>) = inventory
            .iter()
            .cloned()
            .enumerate()
            .partition(|(_, (_, namespace, _))| *namespace != ToolNamespace::MCP);
        let (builtin_coordinates, builtin_defs): (Vec<_>, Vec<_>) = builtin_entries
            .into_iter()
            .flat_map(|(coordinate, (definition, _, _))| {
                filter_cursor_tools_by_plan_mode(vec![definition], plan_active)
                    .into_iter()
                    .map(move |definition| (coordinate, definition))
            })
            .unzip();
        let mut mcp_entries: Vec<_> = mcp_entries
            .into_iter()
            .filter(|(_, (definition, _, _))| {
                xai_grok_mcp::servers::parse_mcp_qualified_name(&definition.function.name).is_some()
            })
            .flat_map(|(coordinate, (definition, _, _))| {
                filter_cursor_tools_by_plan_mode(vec![definition], plan_active)
                    .into_iter()
                    .map(move |definition| (coordinate, ToolSpec::from(definition)))
            })
            .collect();
        mcp_entries.sort_by(|a, b| a.1.name.cmp(&b.1.name));
        let (mcp_coordinates, mcp_specs): (Vec<_>, Vec<_>) = mcp_entries.into_iter().unzip();
        PreparedTurnTools {
            builtin_defs,
            mcp_specs,
            inventory,
            builtin_coordinates,
            mcp_coordinates,
            native_inputs,
            messages_variant: None,
        }
    }

    pub(super) fn prepared_tool_bundle(&self, prepared: &PreparedTurnTools) -> ToolSpecBundle {
        let builtins = prepared
            .builtin_coordinates
            .iter()
            .zip(&prepared.builtin_defs)
            .flat_map(|(coordinate, definition)| {
                self.turn_base_tool_specs(std::slice::from_ref(definition))
                    .into_iter()
                    .map(move |spec| (*coordinate, spec))
            });
        let mcp = prepared
            .mcp_coordinates
            .iter()
            .copied()
            .zip(prepared.mcp_specs.iter().cloned());
        let selected: Vec<_> = builtins.chain(mcp).collect();
        let positions: Vec<_> = selected.iter().map(|(position, _)| *position).collect();
        let specs: Vec<_> = selected.iter().map(|(_, spec)| spec.clone()).collect();
        let inputs = prepared
            .native_inputs
            .as_ref()
            .and_then(|inputs| inputs.select_exposure(&positions, &specs).ok())
            .map(std::sync::Arc::new);
        let bundle = ToolSpecBundle::from_selected(prepared.inventory.clone(), selected)
            .with_native_inputs(inputs);
        if let Some(variant) = &prepared.messages_variant {
            bundle.with_messages_variant(self.prepared_tool_bundle(variant))
        } else {
            bundle
        }
    }

    pub(super) fn turn_native_tool_candidates(
        &self,
        prepared: &PreparedTurnTools,
    ) -> xai_chat_state::NativeToolCandidates {
        BridgeDeclarationProjection::prepared(
            self.prepared_tool_bundle(prepared),
            prepared
                .mcp_specs
                .iter()
                .map(|spec| spec.name.clone())
                .collect(),
        )
        .candidates()
    }

    pub(super) async fn prepare_tool_definitions_timed(&self) -> (Vec<ToolDefinition>, u64) {
        let prep_span = region::Region::from_span(tracing::info_span!(
            "turn.tool_prep",
            mcp_wait_ms = tracing::field::Empty,
            total_prep_ms = tracing::field::Empty,
            tool_count = tracing::field::Empty,
        ));
        let mcp_wait_start = tokio::time::Instant::now();
        let mcp_wait_ms = self.wait_for_tool_preparation().await;

        let defs = self.prepare_tool_definitions_inner().await;
        prep_span.span().record("mcp_wait_ms", mcp_wait_ms as i64);
        prep_span
            .span()
            .record("total_prep_ms", mcp_wait_start.elapsed().as_millis() as i64);
        prep_span.span().record("tool_count", defs.len() as i64);
        prep_span.close();
        (defs, mcp_wait_ms)
    }

    pub(super) async fn prepare_tool_definitions(&self) -> Vec<ToolDefinition> {
        self.prepare_tool_definitions_timed().await.0
    }

    /// The exact tool specs a turn sends before its structured-output append.
    /// Shared with `SnapshotToolDefinitions` so verbatim mirrors preserve the parent schema.
    pub(crate) fn turn_base_tool_specs(&self, defs: &[ToolDefinition]) -> Vec<ToolSpec> {
        // apex-waj.86: the operator's per-row withheld names, resolved off the
        // current row. Route-neutral by construction: the admitted-route
        // lowering (responses.rs) is the only consumer of `exposure`, so an
        // un-admitted route stays byte-identical and an unmarked row withholds
        // nothing.
        let model = self.switches.turn.borrow().as_ref()
            .map(|turn| turn.snapshot.binding.config.model.clone())
            .unwrap_or_else(|| self.models_manager.current_model_id().0.to_string());
        let deferred = self.models_manager.model_deferred_tools(&model);
        defs.iter()
            .map(|td| {
                let mut spec = ToolSpec::from(td.clone());
                if deferred.contains(&td.function.name) {
                    spec.exposure = xai_grok_sampling_types::ToolExposure::Deferred;
                }
                spec
            })
            .collect()
    }

    /// Hosted tools with overrides applied, plus the applied overrides to echo, in one pass.
    fn resolve_hosted(
        &self,
    ) -> (
        Vec<xai_grok_sampling_types::HostedTool>,
        xai_grok_sampling_types::ToolOverrides,
    ) {
        let mut tools = self.agent.borrow().hosted_tools().to_vec();
        let applied = xai_grok_sampling_types::apply_tool_overrides(
            &mut tools,
            self.tool_overrides.borrow().as_ref(),
        );
        (tools, applied)
    }

    /// Ungated. Prefer [`Self::hosted_tools_for_turn`], which folds in the backend-search gate.
    pub(crate) fn effective_hosted_tools(&self) -> Vec<xai_grok_sampling_types::HostedTool> {
        self.resolve_hosted().0
    }

    pub(crate) fn hosted_tools_for_turn(&self) -> Vec<xai_grok_sampling_types::HostedTool> {
        if self.backend_search_active() {
            self.effective_hosted_tools()
        } else {
            Vec::new()
        }
    }

    /// The applied overrides to echo, or `None` when backend search is off.
    pub(crate) fn effective_tool_overrides(
        &self,
    ) -> Option<xai_grok_sampling_types::ToolOverrides> {
        if !self.backend_search_active() {
            return None;
        }
        let applied = self.resolve_hosted().1;
        (!applied.is_empty()).then_some(applied)
    }

    pub(crate) fn backend_search_active(&self) -> bool {
        self.agent.borrow().backend_search_enabled() && self.supports_backend_search.get()
    }

    /// Set the per-turn override and emit it before any turn runs, so a subagent spawned this turn inherits it.
    pub(crate) fn set_tool_overrides(&self, overrides: xai_grok_sampling_types::ToolOverrides) {
        *self.tool_overrides.borrow_mut() = Some(overrides);
        self.emit_resolved_tool_overrides();
    }

    /// Fold a per-turn update at promotion: an object sets, `null` clears to the seed, absent leaves.
    pub(crate) fn apply_tool_overrides_update(
        &self,
        update: Option<xai_grok_sampling_types::ToolOverridesUpdate>,
    ) {
        let Some(update) = update else { return };
        {
            let mut slot = self.tool_overrides.borrow_mut();
            *slot = update.apply(slot.take());
        }
        self.emit_resolved_tool_overrides();
    }

    /// Store this session's cutoff in the cell a subagent spawn reads.
    /// Not gated on backend search, so a bounded parent bounds a searching child even if it isn't searching.
    pub(crate) fn emit_resolved_tool_overrides(&self) {
        let seed = self.agent.borrow().definition().tool_overrides.clone();
        let effective = resolve_configured_cutoff(seed, self.tool_overrides.borrow().as_ref());
        self.resolved_tool_overrides
            .store((!effective.is_empty()).then(|| std::sync::Arc::new(effective)));
    }

    pub(super) async fn prepare_tool_definitions_inner(&self) -> Vec<ToolDefinition> {
        // Clone `ToolBridge` under a *short* `agent` RefCell borrow, then await on the Arc
        // Never hold `self.agent.borrow()` across `.await`
        // Prefire runs `spawn_local` on the same LocalSet as the turn loop, so a parked borrow here would panic if turn/compact/cancel also borrowed it
        let bridge = self.agent.borrow().tool_bridge().clone();

        // Local mode: tool search is always enabled
        let defs = if self.mcp_file_forms_hidden().await {
            bridge.tool_definitions_builtins_only_inline_mcp().await
        } else {
            bridge.tool_definitions_builtins_only().await
        };

        let plan_active = self.plan_mode.lock().is_active();
        filter_cursor_tools_by_plan_mode(defs, plan_active)
    }

    pub(super) fn prepare_parent_tool_bundle(&self) -> ToolSpecBundle {
        let variants = self.turn_inventory().tool_definition_variants();
        let full: Vec<_> = variants
            .iter()
            .map(|entry| (entry.definition.clone(), entry.namespace, entry.kind))
            .collect();
        let messages: Vec<_> = variants
            .into_iter()
            .map(|entry| (entry.inline_mcp_definition, entry.namespace, entry.kind))
            .collect();
        self.parent_tool_bundle_from_inventory(full.into())
            .with_messages_variant(self.parent_tool_bundle_from_inventory(messages.into()))
    }

    fn parent_tool_bundle_from_inventory(
        &self,
        inventory: child_tool_projection::ToolIdentityInventory,
    ) -> ToolSpecBundle {
        let prepared = self.native_tools_from_inventory(inventory.clone());
        let selected: Vec<_> = prepared
            .builtin_coordinates
            .iter()
            .copied()
            .zip(&prepared.builtin_defs)
            .flat_map(|(coordinate, definition)| {
                self.turn_base_tool_specs(std::slice::from_ref(definition))
                    .into_iter()
                    .map(move |spec| (coordinate, spec))
            })
            .collect();
        ToolSpecBundle::from_selected(inventory, selected)
            .child_safe(child_tool_projection::ChildToolProjection::VerbatimMirror)
    }

    /// Messages-backed models never see `use_tool`'s file forms: the Anthropic Messages API rejects the schema's
    /// root-level union (`oneOf`) with HTTP 400, which fails every turn. Checked per request because a model switch
    /// mid-session keeps the finalized toolset.
    pub(crate) async fn mcp_file_forms_hidden(&self) -> bool {
        if let Some(turn) = self.switches.turn.borrow().as_ref() {
            return turn.snapshot.binding.config.api_backend
                == xai_grok_sampling_types::ApiBackend::Messages;
        }
        self.chat_state_handle
            .get_sampling_config()
            .await
            .is_some_and(|config| {
                config.api_backend == xai_grok_sampling_types::ApiBackend::Messages
            })
    }

    pub(super) fn model_auth_facts(&self, model_id: &str) -> crate::agent::config::ModelAuthFacts {
        self.model_auth_state(model_id).0
    }

    fn model_auth_provider(
        &self,
        captured: &xai_chat_state::RequestTransportBinding,
    ) -> Option<xai_grok_login::AuthProviderRef> {
        if let Some(scope) = captured
            .credentials
            .route
            .as_ref()
            .and_then(|route| route.helper_scope.as_ref())
        {
            let (_, provider) =
                crate::agent::config::resolve_model_auth_facts_and_provider(&scope.model_key);
            return provider.filter(|p| p.scope().as_ref() == Some(scope));
        }
        self.model_auth_state(&captured.config.model)
            .1
            .filter(|p| !p.requires_reload())
    }

    /// Drop the memoized per-model auth state; see [`Self::model_auth_memo`] for why each model/credential chokepoint must call this.
    pub(crate) fn invalidate_model_auth_memo(&self) {
        self.model_auth_memo.replace(None);
    }

    /// Retain definite non-command auth facts. A command binding always needs a fresh load.
    fn model_auth_state(
        &self,
        model_id: &str,
    ) -> (
        crate::agent::config::ModelAuthFacts,
        Option<xai_grok_login::AuthProviderRef>,
    ) {
        use crate::agent::auth_method::ModelByok;
        use crate::session::acp_session::ModelAuthMemo;
        if let Some(memo) = self.model_auth_memo.borrow().as_ref()
            && memo.model_id == model_id
            && memo.facts.byok != ModelByok::Unknown
            && memo.provider.as_ref().is_none_or(|p| !p.requires_reload())
        {
            return (memo.facts, memo.provider.clone());
        }
        let (fresh, provider) =
            crate::agent::config::resolve_model_auth_facts_and_provider(model_id);
        if fresh.byok == ModelByok::Unknown {
            if let Some(memo) = self.model_auth_memo.borrow().as_ref()
                && memo.model_id == model_id
                && memo.provider.is_none()
            {
                return (memo.facts, None);
            }
            self.invalidate_model_auth_memo();
            return (fresh, provider);
        }
        *self.model_auth_memo.borrow_mut() = Some(ModelAuthMemo {
            model_id: model_id.to_string(),
            facts: fresh,
            provider: provider.clone(),
        });
        (fresh, provider)
    }

    fn uses_command(binding: &xai_chat_state::RequestTransportBinding) -> bool {
        binding.credentials.route.as_ref().is_some_and(|route| {
            route.provider.auth_method == xai_grok_shell_base::provider::AuthMethod::ExecCommand
                && route.provider.matches_endpoint(&binding.config.base_url)
        })
    }

    /// The single writer of a provider mint/rotation into chat-state credentials.
    async fn set_chat_api_key(
        &self,
        new_key: String,
        captured: &xai_chat_state::RequestTransportBinding,
    ) {
        self.chat_state_handle
            .patch_api_key(captured.clone(), Some(new_key))
            .await;
    }

    /// Pre-turn arm for a provider-backed model: mint on a cold cache, re-mint near expiry, and adopt a rotation that chat state missed.
    /// No-op when `current_key` is already the fresh cached token.
    async fn refresh_provider_token_pre_turn(
        &self,
        provider: &xai_grok_login::AuthProviderRef,
        current_key: Option<&str>,
        model_id: &str,
        captured: &xai_chat_state::RequestTransportBinding,
    ) -> Option<String> {
        if !provider.permits(model_id, &captured.config.base_url) {
            return None;
        }
        match provider.ensure_fresh_token(current_key).await {
            xai_grok_login::ProviderRefreshOutcome::Rotated(new_key) => {
                tracing::info!(
                    model = %model_id,
                    provider = %provider.name,
                    cold = current_key.is_none(),
                    "auth provider token rotated pre-turn"
                );
                self.set_chat_api_key(new_key.clone(), captured).await;
                Some(new_key)
            }
            xai_grok_login::ProviderRefreshOutcome::Unchanged => None,
            // A genuine mint failure; the 401 arm handles the rejection.
            xai_grok_login::ProviderRefreshOutcome::MintFailed => {
                tracing::warn!(
                    session_id = %self.session_info.id.0,
                    provider = %provider.name,
                    model = %model_id,
                    "auth provider pre-turn refresh failed"
                );
                xai_grok_telemetry::unified_log::warn(
                    "auth provider pre-turn refresh failed",
                    Some(self.session_info.id.0.as_ref()),
                    Some(serde_json::json!({
                        "provider": provider.name,
                        "model": model_id,
                        "cold": current_key.is_none(),
                    })),
                );
                None
            }
            // Unusable provider: already warned once, no per-turn breadcrumb.
            xai_grok_login::ProviderRefreshOutcome::Unusable => None,
        }
    }

    /// Rotate the failed binding and conditionally update its actor source after a provider 401.
    /// A missing key means the cold mint failed and the request went out unauthenticated, so mint instead.
    /// Returns `false` when the fresh-mint guard blocked the re-run or the helper failed; the 401 then becomes a terminal error.
    async fn try_provider_401_recovery(
        &self,
        provider: &xai_grok_login::AuthProviderRef,
        captured: &mut xai_chat_state::RequestTransportBinding,
    ) -> bool {
        if !provider.permits(&captured.config.model, &captured.config.base_url)
            || (provider.requires_reload() && !Self::uses_command(captured))
        {
            return false;
        }
        let rejected_key = captured.credentials.api_key.clone();
        let recovered = match rejected_key {
            Some(ref rejected_key) => provider.recover_rejected_token(rejected_key).await,
            None => provider.ensure_fresh_token(None).await.rotated(),
        };
        let Some(new_key) = recovered else {
            tracing::warn!(
                session_id = %self.session_info.id.0,
                provider = %provider.name,
                "auth recovery: sampler 401, provider re-mint declined or failed"
            );
            xai_grok_telemetry::unified_log::warn(
                "auth recovery: sampler 401, provider re-mint declined or failed",
                Some(self.session_info.id.0.as_ref()),
                Some(serde_json::json!({ "provider": provider.name })),
            );
            return false;
        };
        tracing::info!(
            session_id = %self.session_info.id.0,
            provider = %provider.name,
            "auth recovery: sampler 401, auth provider re-mint, retrying"
        );
        xai_grok_telemetry::unified_log::info(
            "auth recovery: sampler 401, auth provider re-mint, retrying",
            Some(self.session_info.id.0.as_ref()),
            None,
        );
        self.set_chat_api_key(new_key.clone(), captured).await;
        captured.credentials.api_key = Some(new_key);
        true
    }

    /// Gate inputs for `model_id` routed to `base_url`.
    /// See [`crate::agent::auth_method::session_token_auth_gate`] for the rationale.
    /// `base_url` keeps an `Unknown` BYOK status refreshable only against first-party xAI hosts.
    pub(super) fn auth_gate(&self, model_id: &str, base_url: &str) -> SessionTokenAuthGate {
        if let Some(turn) = self.switches.turn.borrow().as_ref()
            && turn.snapshot.binding.config.model == model_id
            && turn.snapshot.binding.config.base_url == base_url
        {
            return turn.auth_gate;
        }
        let byok = self.model_auth_facts(model_id).byok;
        let auth_method = self.auth_method_id.load();
        SessionTokenAuthGate::new(auth_method.as_deref(), byok, base_url)
    }

    /// Emit a unified-log breadcrumb whenever the session-token refresh gate sees an `Unknown` per-model BYOK status on a session-based method.
    /// The uploaded per-turn unified log then shows whether the first-party-endpoint fallback kept refresh active or withheld it.
    /// A burst of these is itself the signal that `Unknown` is being hit in the field.
    fn log_auth_gate_unknown(&self, site: &str, gate: SessionTokenAuthGate, base_url: &str) {
        use crate::agent::auth_method::ModelByok;
        if gate.model_byok != ModelByok::Unknown || !gate.is_session_based {
            return;
        }
        let refresh_active = gate.active();
        let ctx = serde_json::json!({
            "site": site,
            "model_byok": gate.model_byok.as_ref(),
            "is_session_based": gate.is_session_based,
            "endpoint_is_first_party": gate.endpoint_is_first_party,
            "refresh_active": refresh_active,
            "base_url": base_url,
        });
        let sid = Some(self.session_info.id.0.as_ref());
        if refresh_active {
            xai_grok_telemetry::unified_log::info(
                "auth gate: Unknown BYOK on first-party endpoint — session-token refresh kept active",
                sid,
                Some(ctx),
            );
        } else {
            xai_grok_telemetry::unified_log::warn(
                "auth gate: Unknown BYOK on non-first-party endpoint — refresh withheld (may surface stale-token 401)",
                sid,
                Some(ctx),
            );
        }
    }

    pub(super) async fn capture_transport_binding_or_default(
        &self,
    ) -> xai_chat_state::RequestTransportBinding {
        self.chat_state_handle
            .capture_transport_binding()
            .await
            .unwrap_or_else(|| xai_chat_state::RequestTransportBinding {
                config: uncaptured_transport_sampling_config(&self.models_manager),
                credentials: Default::default(),
            })
    }

    /// Reconstruct from one atomic pair, retaining the legacy unavailable-actor fallback.
    pub(super) async fn reconstruct_full_config(&self) -> SamplingConfig {
        let pinned = self.switches.turn.borrow().as_ref().map(|turn| turn.snapshot.binding.clone());
        let binding = match pinned {
            Some(binding) => binding,
            None => self.capture_transport_binding_or_default().await,
        };
        #[cfg(test)]
        tests::install_after_legacy_capture(self).await;
        self.reconstruct_full_config_from_binding(&binding).await
    }

    async fn refresh_session_auth_from_binding(
        &self,
        binding: &xai_chat_state::RequestTransportBinding,
    ) {
        let cfg = &binding.config;
        let gate = self.auth_gate(&cfg.model, &cfg.base_url);
        self.log_auth_gate_unknown("reconstruct_full_config", gate, &cfg.base_url);
        if gate.active()
            && binding
                .credentials
                .route
                .as_ref()
                .is_none_or(|route| route.provider.allows_session(&cfg.base_url))
            && let Some(am) = self.auth_manager.as_ref()
        {
            #[cfg(test)]
            tests::record_binding_refresh("gated_auth", &cfg.model, &cfg.base_url);
            let _ = am.auth().await;
        }
    }

    pub(super) async fn reconstruct_full_config_from_binding(
        &self,
        binding: &xai_chat_state::RequestTransportBinding,
    ) -> SamplingConfig {
        self.refresh_session_auth_from_binding(binding).await;
        self.assemble_sampler_config_without_refresh(binding).await
    }

    /// Refresh-free turn overrides, including the child and session-local fields.
    pub(super) async fn turn_sampler_config_from_binding(
        &self,
        binding: &xai_chat_state::RequestTransportBinding,
    ) -> SamplingConfig {
        let mut sampler_config = self.assemble_sampler_config_without_refresh(binding).await;
        if self.tool_context.task_output_token_budget.is_some()
            || self.tool_context.sampler_retry_only_before_output
        {
            sampler_config.doom_loop_recovery = None;
        }
        sampler_config.idle_timeout_secs = Some(self.inference_idle_timeout.as_secs());
        sampler_config
    }

    pub(super) async fn prepare_bound_sampler_for_turn(
        &self,
        binding: &mut xai_chat_state::RequestTransportBinding,
    ) -> SamplingConfig {
        self.refresh_token_if_expired_from_binding(binding).await;
        self.refresh_session_auth_from_binding(binding).await;
        let sampler_config = self.turn_sampler_config_from_binding(binding).await;
        #[cfg(test)]
        tests::record_binding_config("default", &sampler_config);
        self.sampler_handle.update_config(sampler_config.clone());
        sampler_config
    }

    pub(super) async fn prepare_chat_completion_from_binding(
        &self,
        binding: &mut xai_chat_state::RequestTransportBinding,
        force_http1: bool,
    ) -> Result<xai_grok_sampler::SamplingClient, acp::Error> {
        self.refresh_token_if_expired_from_binding(binding).await;
        let mut full_config = self.reconstruct_full_config_from_binding(binding).await;
        full_config.force_http1 = force_http1;
        #[cfg(test)]
        tests::record_binding_config("chat", &full_config);
        xai_grok_sampler::SamplingClient::new(full_config).map_err(|e| self.to_acp_error(e))
    }

    /// Assemble captured transport fields with dynamic headers and a live bearer resolver.
    pub(super) async fn assemble_sampler_config_without_refresh(
        &self,
        binding: &xai_chat_state::RequestTransportBinding,
    ) -> SamplingConfig {
        #[allow(clippy::items_after_statements)]
        #[derive(Debug)]
        struct TraceContextInjector;
        impl xai_grok_sampler::HeaderInjector for TraceContextInjector {
            fn inject(&self, headers: &mut reqwest::header::HeaderMap) {
                if let Some(tp) = xai_grok_otel::current_traceparent()
                    && let Ok(v) = reqwest::header::HeaderValue::from_str(&tp)
                {
                    headers.insert("traceparent", v);
                }
            }

            fn set_span_parent(&self, span: &tracing::Span, traceparent: &str) {
                if !xai_grok_otel::set_parent_from_traceparent(span, traceparent) {
                    tracing::debug!(
                        traceparent = %traceparent,
                        "HTTP span did not adopt its trace parent"
                    );
                }
            }
        }

        let cfg = binding.config.clone();
        let creds = binding.credentials.clone();
        let pinned = self.switches.turn.borrow().clone().filter(|turn| {
            let source = &turn.snapshot.binding;
            source.config.model == cfg.model
                && source.config.api_backend == cfg.api_backend
                && source.config.base_url == cfg.base_url
                && source.credentials.route == creds.route
        });
        let route = pinned.as_ref().map(|turn| turn.route.clone()).unwrap_or_else(||
            crate::agent::config::captured_route(&creds, &cfg, &self.models_manager.models()));
        let model_family = route.model_family;
        let strict_responses_input = route.strict_responses_input;
        let normalize_content_types = route.normalize_content_types;
        let gate = self.auth_gate(&cfg.model, &cfg.base_url);
        let session_allowed = route.provider.allows_session(&cfg.base_url);
        let use_bearer_resolver = gate.active() && session_allowed;
        // Session path: only seed a wire-valid AT
        // Hard-expired keys must not land in default headers when the resolver has nothing to stamp
        let api_key = if use_bearer_resolver {
            // `use_bearer_resolver` means the endpoint is a first-party xAI URL.
            // A session from another authority must not seed the default headers either.
            self.auth_manager
                .as_ref()
                .filter(|_| ActiveAuthBackend::default().is_xai_authority())
                .and_then(|am| am.current_wire_valid())
                .filter(|auth| pinned.as_ref().is_none_or(|turn|
                    turn.account.as_ref() == Some(&AccountScope::from(auth))))
                .map(|auth| auth.key)
        } else {
            creds.api_key.filter(|_| {
                creds.auth_type != xai_chat_state::AuthType::SessionToken || session_allowed
            })
        };
        let auth_scheme = route.provider.auth_scheme;
        let mut extra_headers = cfg.extra_headers;
        crate::agent::config::inject_route_headers(
            &mut extra_headers,
            &route.provider,
            &cfg.base_url,
        );
        let compaction_at_tokens = self.compaction_at_tokens.get();
        let compactions_remaining = self.compactions_remaining.get();
        if compactions_remaining.is_some() || compaction_at_tokens.is_some() {
            let has_compaction_summary = self
                .chat_state_handle
                .get_last_compaction_prompt_index()
                .await
                .is_some();
            if let Some(value) =
                compactions_remaining.and_then(|c| c.resolve(has_compaction_summary))
            {
                extra_headers.insert("x-compactions-remaining".to_string(), value.to_string());
            }
            // Send on the uncompacted prefix; drop the header once the session compacts.
            if !has_compaction_summary
                && let Some(value) = compaction_at_tokens.and_then(|c| {
                    c.resolve(
                        cfg.context_window.get(),
                        self.compaction.threshold_percent.get(),
                    )
                })
            {
                extra_headers.insert("x-compaction-at".to_string(), value.to_string());
            }
        }
        let extra_response_includes = crate::agent::config::response_include_extensions(
            &route,
            &cfg.api_backend,
            &cfg.base_url,
        );
        let request_compression = crate::util::config::resolve_compression(&route, &cfg.base_url);
        let sampler_config = SamplingConfig {
            session_betas: self.sampler_handle.session_betas(),
            codex_child: self.startup_hints.parent_session_id.as_ref()
                .filter(|_| self.tool_context.subagent_depth > 0)
                .map(|parent| xai_grok_sampler::config::CodexChild {
                    parent_thread_id: parent.clone(),
                    window_id: self.session_info.id.0.to_string(),
                }),
            route: Some(route),
            api_key,
            base_url: cfg.base_url,
            mtls_cert_dir: cfg.mtls_cert_dir,
            model: cfg.model,
            max_completion_tokens: cfg.max_completion_tokens,
            temperature: cfg.temperature,
            top_p: cfg.top_p,
            api_backend: cfg.api_backend,
            auth_scheme,
            uses_session_token: session_allowed,
            request_compression,
            extra_headers,
            conversation_group_id: cfg.conversation_group_id,
            extra_response_includes,
            query_params: cfg.query_params.clone(),
            env_http_headers: cfg.env_http_headers.clone(),
            context_window: cfg.context_window.get(),
            max_request_bytes: cfg.max_request_bytes,
            client_version: creds.client_version,
            reasoning_effort: cfg.reasoning_effort,
            ultra_wire_effort: cfg.ultra_wire_effort,
            reasoning_summary: cfg.reasoning_summary,
            force_http1: false,
            max_retries: cfg.max_retries.or(Some(self.max_retries)),
            rate_limit_retry_threshold: cfg.rate_limit_retry_threshold,
            cache_ttl: cfg.cache_ttl.clone(),
            thinking_replay: cfg.thinking_replay.clone(),
            top_k: cfg.top_k,
            stop_sequences: cfg.stop_sequences.clone(),
            disable_parallel_tool_use: cfg.disable_parallel_tool_use,
            tool_cache_breakpoint: cfg.tool_cache_breakpoint,
            tool_search_variants: cfg.tool_search_variants.clone(),
            server_tools: None,
            mcp_servers: None,
            mcp_toolset_server: None,
            stream_tool_calls: cfg.stream_tool_calls.unwrap_or(false),
            idle_timeout_secs: None,
            client_identifier: self.client_identifier.clone(),
            deployment_id: xai_grok_cloud_config::managed_config::resolve_deployment_id(
                xai_grok_cloud_config::managed_config::resolve_deployment_key().as_deref(),
            ),
            user_id: self
                .auth_manager
                .as_ref()
                .and_then(|am| am.current_or_expired())
                .filter(|a| a.is_xai_auth())
                .map(|a| a.user_id),
            origin_client: self.origin_client.clone(),
            // Attribute sampler 401s against the bearer sent on the wire.
            // `None` for sessions spawned without an `AuthManager` (BYOK direct, certain test fixtures)
            attribution_callback: self.attribution_callback.clone(),
            // Per-request bearer override is only valid for session-token auth.
            // Explicit API-key/env-key models must keep their configured bearer and must not be overwritten by the interactive session token
            bearer_resolver: if use_bearer_resolver {
                self.auth_manager.as_ref().map(|am| {
                    if let Some(turn) = &pinned {
                        Arc::new(TurnBearer {
                            manager: am.clone(),
                            scope: turn.account.clone(),
                        }) as xai_grok_sampler::SharedBearerResolver
                    } else {
                        xai_grok_login::credential_provider::WireValidBearerResolver::shared(am.clone())
                    }
                })
            } else {
                None
            },
            supports_backend_search: self.supports_backend_search.get(),
            compactions_remaining: self.compactions_remaining.get(),
            compaction_at_tokens: self.compaction_at_tokens.get(),
            // The sampler sends the opt-in header itself when this is set.
            doom_loop_recovery: self.doom_loop_recovery,
            header_injector: Some(std::sync::Arc::new(TraceContextInjector)),
            model_family,
            strict_responses_input,
            normalize_content_types,
        };
        #[cfg(test)]
        let sampler_config = match &self.switches.mock_session_server {
            Some(server) => super::auth_retry_budget_tests::loopback_config(server, sampler_config),
            None => sampler_config,
        };
        #[cfg(test)]
        tests::record_binding_config("assembled", &sampler_config);
        sampler_config
    }

    /// Install the auto-mode permission classifier with a live LLM side-query.
    /// A channel bridges the `Send` permission actor.
    /// The heuristic runs only when the side-query errors or returns unparseable text.
    pub(crate) async fn wire_permission_auto_llm_classifier(self: &Arc<Self>) {
        // `is_auto_mode()` is only true when the gated `set_auto_mode` call sites (spawn and SetAutoMode) flipped the permission manager to auto
        // This guard already prevents wiring whenever the feature gate is off
        if !self.permissions.is_auto_mode() {
            return;
        }
        // Idempotency: if a side-query worker is already wired, don't spawn another.
        // Reconnect (load_session) and repeated SetAutoMode { enabled: true } can call this again
        // Re-wiring would leak the prior spawn_local worker blocked on a dropped receiver while a new task handles requests
        if self.permissions.has_llm_side_query() {
            return;
        }
        // Resolve the `[auto_mode]` config (local config, then remote, then the built-in default)
        // When auto mode is enabled and unconfigured, the classifier uses the current model at low reasoning effort (if the model supports it)
        // It uses the `just_command` prompt; local config and remote settings override these
        let auto_cfg = crate::util::config::resolve_auto_mode_config_from_disk();
        let session_model = self
            .chat_state_handle
            .get_sampling_config()
            .await
            .map(|c| c.model)
            .unwrap_or_default();
        // Route the classifier to a dedicated model when a slug is configured
        // A None or unresolvable slug falls back to the session client and model
        let aux_classifier_sampler = match auto_cfg.classifier_model.as_deref() {
            Some(slug) => self.resolve_auto_classifier_sampler(slug).await,
            None => None,
        };
        // Built-in defaults: the just_command prompt, and low effort if the model ACTUALLY used supports it
        // That model is the resolved aux model, else the session model we fall back to when the slug is unset/unresolvable
        // Explicit config overrides
        let models = self.models_manager.models();
        let effective_supports_re = crate::agent::config::effective_classifier_supports_re(
            aux_classifier_sampler
                .as_ref()
                .map(|(_, model, _)| model.as_str()),
            &session_model,
            &models,
        );
        let (prompt_type, classifier_reasoning_effort) =
            crate::util::config::auto_mode_classifier_defaults(&auto_cfg, effective_supports_re);
        let classify_timeout = crate::util::config::auto_mode_classify_timeout(&auto_cfg);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(
            Vec<xai_grok_workspace::permission::ClassifierMessage>,
            tokio::sync::oneshot::Sender<
                Result<String, xai_grok_workspace::permission::ClassifierFailure>,
            >,
        )>();
        let session = Arc::clone(self);
        // One shared worker serializes parent and subagent classifier requests.
        tokio::task::spawn_local(async move {
            while let Some((messages, respond_to)) = rx.recv().await {
                let request_span = region!("permission.classifier_request", Parent::Root);
                let result = async {
                    let (sampling_client, model, context_window) = match &aux_classifier_sampler {
                        Some((client, model, context_window)) => {
                            (client.clone(), model.clone(), *context_window)
                        }
                        None => {
                            session.refresh_token_if_expired().await;
                            let config = session.reconstruct_full_config().await;
                            let context_window = config.context_window;
                            let model = config.model.clone();
                            let client = xai_grok_sampler::SamplingClient::new(config).map_err(|e| {
                                xai_grok_workspace::permission::ClassifierFailure::TransportError(
                                    e.to_string(),
                                )
                            })?;
                            (client, model, context_window)
                        }
                    };
                    let session_id = session.session_info.id.to_string();
                    let items = messages
                        .into_iter()
                        .map(|m| match m.role {
                            xai_grok_workspace::permission::ClassifierMessageRole::System => {
                                ConversationItem::system(m.text)
                            }
                            xai_grok_workspace::permission::ClassifierMessageRole::User => {
                                ConversationItem::user(m.text)
                            }
                        })
                        .collect::<Vec<_>>();
                    let input_tokens = xai_chat_state::estimate_conversation_tokens(&items);
                    if !classifier_request_fits_context(input_tokens, context_window) {
                        return Err(
                            xai_grok_workspace::permission::ClassifierFailure::TransportError(
                                "permission auto classifier request exceeds context window"
                                    .to_owned(),
                            ),
                        );
                    }
                    let request = ConversationRequest {
                        items,
                        tools: vec![],
                        hosted_tools: vec![],
                        tool_choice: None,
                        model: Some(model),
                        // Thinking modes can reject explicit temperature or output limits, so retain provider defaults; the schema bounds output
                        temperature: None,
                        max_output_tokens: None,
                        // Structured output: constrain the model to the {thinking, shouldBlock, reason} schema
                        // The response is then guaranteed parseable (parity with forced-classify tooling)
                        json_schema: Some(
                            xai_grok_workspace::permission::classifier_output_json_schema(),
                        ),
                        // Resolved `[auto_mode]` effort: explicit config/remote, else the built-in `Low` default when the model supports it
                        // None means the provider default
                        reasoning_effort: classifier_reasoning_effort,
                        x_grok_conv_id: Some(format!("perm-classifier-{}", uuid::Uuid::new_v4())),
                        x_grok_req_id: Some(format!("xai-perm-auto-{}", uuid::Uuid::new_v4())),
                        x_grok_session_id: Some(session_id),
                        x_grok_agent_id: Some(xai_grok_telemetry::id::agent_id()),
                        ..ConversationRequest::default()
                    };
                    let request = super::side_call::utility_request(sampling_client.api_backend(), request);
                    let fut = sampling_client.conversation_collect(request);
                    let response = tokio::time::timeout(classify_timeout, fut)
                        .await
                        .map_err(|_| xai_grok_workspace::permission::ClassifierFailure::Timeout)?
                        .and_then(super::side_call::require_text_response)
                        .map_err(|e| {
                            xai_grok_workspace::permission::ClassifierFailure::TransportError(
                                e.to_string(),
                            )
                        })?;
                    Ok(response.assistant_text())
                }
                .await;
                if let Err(error) = &result {
                    tracing::warn!(%error, "permission auto classifier side-query failed");
                }
                request_span.close();
                let _ = respond_to.send(result);
            }
        });
        let clf =
            xai_grok_workspace::permission::LlmPermissionClassifier::with_channel(tx, prompt_type);
        debug_assert!(
            clf.has_side_query(),
            "channel-wired classifier must report has_side_query"
        );
        self.permissions.set_classifier_with_side_query(clf, true);
        tracing::info!(
            session_id = %self.session_info.id,
            "Wired live LLM permission auto-mode classifier (session sampling channel)"
        );
    }

    /// Resolve a standalone aux-model `SamplerConfig` for `slug` via the shared catalog routing, gathering the session-local auth context once.
    /// The routing is Tier-1 catalog creds / Tier-2 xAI-proxy via session token / `XAI_API_KEY` / deployment key.
    /// Shared by image-describe and the classifier so the gather can't drift.
    pub(super) async fn resolve_aux_sampler_config(
        &self,
        slug: &str,
    ) -> Option<xai_grok_sampler::SamplerConfig> {
        let creds = self.chat_state_handle.get_credentials().await;
        let session_key = self
            .auth_manager
            .as_ref()
            .and_then(|am| am.current_or_expired().map(|a| a.key.clone()));
        let models = self.models_manager.models();
        let endpoints = self.models_manager.endpoints();
        let disable_api_key_auth = self
            .auth_manager
            .as_ref()
            .map(|am| am.grok_com_config().api_key_auth_disabled())
            .unwrap_or(false);
        let mut config = crate::agent::config::resolve_aux_model_sampling_config(
            slug,
            &models,
            &endpoints,
            session_key.as_deref(),
            disable_api_key_auth,
            creds.alpha_test_key.clone(),
            creds.client_version.clone(),
        )?;
        config.session_betas = self.sampler_handle.session_betas();
        Some(config)
    }

    /// Resolve a dedicated sampler for the Auto-mode classifier model `slug`, stamping session-local auth/attribution like image-describe.
    /// Image-describe relies on the resolver, not a config override, for `base_url`/`api_backend` so credentials stay consistent.
    /// `None` means the caller falls back to the session client and model.
    async fn resolve_auto_classifier_sampler(
        &self,
        slug: &str,
    ) -> Option<(xai_grok_sampler::SamplingClient, String, u64)> {
        let active_session_config = self.reconstruct_full_config().await;
        let mut cfg = self.resolve_aux_sampler_config(slug).await?;
        crate::agent::config::stamp_session_local_sampler_fields(
            &mut cfg,
            &active_session_config,
            self.client_identifier.clone(),
            active_session_config.max_retries,
        );
        let model = cfg.model.clone();
        let context_window = cfg.context_window;
        let client = xai_grok_sampler::SamplingClient::new(cfg)
            .map_err(
                |e| tracing::warn!(error = %e, "auto classifier aux sampler build failed; using session model"),
            )
            .ok()?;
        Some((client, model, context_window))
    }

    #[tracing::instrument(
        name = "session.prepare_chat_completion",
        skip_all,
        fields(force_http1)
    )]
    pub(super) async fn prepare_chat_completion(
        &self,
        force_http1: bool,
    ) -> Result<xai_grok_sampler::SamplingClient, acp::Error> {
        let mut binding = self.capture_transport_binding_or_default().await;
        self.prepare_chat_completion_from_binding(&mut binding, force_http1)
            .await
    }

    // -----------------------------------------------------------------
    // Sampler-driven turn: per-turn config refresh and failure recovery
    // -----------------------------------------------------------------

    // (See `SamplerFailureRecovery` enum near the bottom of the impl block.)

    /// Refresh auth and push a fresh `SamplerConfig` before each turn.
    pub(crate) async fn prepare_sampler_for_turn(&self) {
        let mut binding = self.capture_transport_binding_or_default().await;
        self.prepare_bound_sampler_for_turn(&mut binding).await;
    }

    /// Fold an auth remedy into a turn failure: its advice becomes the tail of the message.
    /// Its `turn_error_type` becomes the classification the client keys its re-auth prompt off.
    fn apply_auth_remedy(
        &self,
        remedy: &xai_grok_login::AuthRemedy,
        message: String,
        status_code: Option<u16>,
    ) -> (&'static str, String) {
        xai_grok_telemetry::unified_log::info(
            "auth: turn failure classified",
            Some(self.session_info.id.0.as_ref()),
            Some(serde_json::json!({
                "status_code": status_code,
                "remedy": format!("{remedy:?}"),
            })),
        );
        let message = match remedy.advice() {
            Some(advice) => format!("{message}\n\n{advice}"),
            None => message,
        };
        (remedy.turn_error_type(), message)
    }

    /// Terminal failure when consecutive Length salvages exceed the cap: executing more calls is not converging, so surface the pre-salvage `MaxTokensTruncation` failure.
    /// The sampler emitted only Completed events for these samples, so the error signal is recorded here.
    pub(crate) async fn fail_turn_length_salvage_exhausted(&self) -> acp::Error {
        let kind = xai_grok_sampler::SamplingErrorKind::MaxTokensTruncation;
        let message = xai_grok_sampling_types::SamplingError::MaxTokensTruncation.to_string();
        self.signals_handle().record_error_typed(kind.as_ref());
        self.log_terminal_failure(kind.as_ref(), None, &message);
        self.send_xai_notification(XaiSessionUpdate::RetryState(
            crate::extensions::notification::RetryState::Failed {
                error_type: kind.as_ref().to_owned(),
                message: message.clone(),
            },
        ))
        .await;
        acp::Error::internal_error().data(crate::sampling::error::terminal_error_data(
            message, None, kind,
        ))
    }

    /// Terminal failure for a turn the auth-retry budget gave up on — outside
    /// [`Self::handle_sampling_failure`], so it owes the client its own
    /// `RetryState::Failed` (the pager's re-auth prompt keys off it).
    pub(crate) async fn fail_turn_auth_budget_exhausted(&self, message: String) -> acp::Error {
        const STATUS: Option<u16> = Some(401);
        let (error_type, message) = match self.auth_manager.as_ref() {
            Some(auth_manager) => self.apply_auth_remedy(
                &auth_manager.auth_remedy().after_retries_exhausted(),
                message,
                STATUS,
            ),
            None => ("auth", message),
        };
        self.log_terminal_failure(error_type, STATUS, &message);
        self.send_xai_notification(XaiSessionUpdate::RetryState(
            crate::extensions::notification::RetryState::Failed {
                error_type: error_type.to_owned(),
                message: message.clone(),
            },
        ))
        .await;
        acp::Error::internal_error().data(crate::sampling::error::error_data_with_status(
            message, STATUS,
        ))
    }

    fn log_terminal_failure(&self, error_type: &str, status_code: Option<u16>, message: &str) {
        let auth = self
            .auth_manager
            .as_ref()
            .and_then(|am| am.current_or_expired());
        let reauthable = is_reauthable_failure(Some(error_type), message);
        xai_grok_telemetry::unified_log::warn(
            "turn.terminal_failure",
            Some(self.session_info.id.0.as_ref()),
            Some(serde_json::json!({
                "error_type": error_type,
                "status_code": status_code,
                "reauthable": reauthable,
                "auth_mode": auth.as_ref().map(|a| format!("{:?}", a.auth_mode)),
                "key_prefix": auth.as_ref().map(|a| xai_grok_auth::bearer_suffix(&a.key).to_owned()),
                "expires_at": auth
                    .as_ref()
                    .and_then(|a| a.expires_at.map(|e| e.to_rfc3339())),
                "message": crate::util::truncate(message, 300),
            })),
        );
    }

    /// The failed request's usage never arrived: fail the task budget closed (budgeted children) or mark the session totals incomplete.
    /// Send-only, not spawned: the mark must be in the actor's mailbox before the completing turn's billing epilogue reads the ledger.
    /// It must also land before a queued prompt promotes and resets the ledger.
    fn mark_turn_usage_unaccounted(self: &Arc<Self>) {
        if self.tool_context.task_output_token_budget.is_some() {
            self.tool_context.fail_task_output_usage_closed();
        } else {
            self.chat_state_handle
                .mark_usage_incomplete_nowait(true, true);
        }
    }

    /// Park eligibility for a credential-less 401: kill switch on, provably no credential on the
    /// wire, a self-healing remedy (manual-login stays terminal). One predicate so the two
    /// fail-closed gates cannot drift.
    fn uncharged_401_park_eligible(
        &self,
        am: &xai_grok_login::AuthManager,
        credential: xai_grok_sampling_types::SentCredential,
    ) -> bool {
        self.uncharged_401_park_enabled
            && credential.is_missing()
            && am.auth_remedy().is_self_healing()
    }

    /// Park outcome plus its log line; `dispatch_skipped` marks the already-parked arm.
    fn park_uncharged_401(
        &self,
        credential: xai_grok_sampling_types::SentCredential,
        dispatch_skipped: bool,
    ) -> SamplerFailureRecovery {
        tracing::warn!(
            session_id = %self.session_info.id.0,
            dispatch_skipped,
            "auth recovery: credential-less 401, parking on uncharged resubmit"
        );
        xai_grok_telemetry::unified_log::warn(
            "auth recovery: credential-less 401, parking on uncharged resubmit",
            Some(self.session_info.id.0.as_ref()),
            dispatch_skipped.then(|| serde_json::json!({ "dispatch": "skipped_already_parked" })),
        );
        SamplerFailureRecovery::RefreshAuthAndResubmit {
            credential,
            store: RecoveredStore::SessionToken,
        }
    }

    /// Classify a terminal sampler failure and decide recovery.
    /// `transient`: turn-loop retry state (the loop owns the counters).
    /// `park`: already parked — a still-credential-less 401 re-parks without a recovery dispatch.
    async fn apply_failure_context(
        &self,
        captured: &xai_chat_state::RequestTransportBinding,
        window: Option<std::num::NonZeroU64>,
    ) {
        if self.compaction.context_window_override.is_none() {
            self.chat_state_handle
                .patch_sampling_fields(
                    captured.clone(),
                    xai_chat_state::SamplingFieldPatch {
                        context_window: window,
                        ..Default::default()
                    },
                )
                .await;
        }
    }
    pub(crate) async fn handle_sampling_failure(
        self: &Arc<Self>,
        error: xai_grok_sampler::SamplingErrorInfo,
        request_binding: &mut xai_chat_state::RequestTransportBinding,
        rate_limit_waits: u32,
        transient: TransientRetryState,
        mid_salvage_continuation: bool,
        park: TurnParkState,
    ) -> Result<SamplerFailureRecovery, acp::Error> {
        use xai_grok_sampler::SamplingErrorKind;

        // A structured replay rejection has already had its one opportunity
        // for request-local repair. A 401 here says nothing about credentials.
        if matches!(error.error_code, Some(xai_grok_sampling_types::ApiErrorCode::ReplayRejected { .. })) {
            self.log_terminal_failure("replay_rejected", error.status_code, &error.message);
            self.send_xai_notification(XaiSessionUpdate::RetryState(
                crate::extensions::notification::RetryState::Failed {
                    error_type: "replay_rejected".to_owned(),
                    message: error.message.clone(),
                },
            ))
            .await;
            return Err(acp::Error::invalid_params().data(error.message));
        }

        // Diagnostic cause text must not trigger salvage, compaction or credential recovery.
        if error.kind == SamplingErrorKind::IncompleteTurn {
            let terminal = crate::sampling::error::SamplingError::incomplete_turn_from_rendered(
                &error.message,
            );
            let message = terminal.to_string();
            self.log_terminal_failure(error.kind.as_ref(), None, &message);
            self.send_xai_notification(XaiSessionUpdate::RetryState(
                crate::extensions::notification::RetryState::Failed {
                    error_type: error.kind.as_ref().to_owned(),
                    message,
                },
            ))
            .await;
            return Err(crate::sampling::error::map_sampling_err_to_acp(terminal));
        }

        // On an in-flight salvage continuation, a max-tokens failure or a probable context overflow is not terminal.
        // Return before the budgeted-child rewrites so the marker survives for workflow children.
        // The request's usage never arrived; account for it fail-closed.
        let encrypted_content_mismatch = matches!(error.kind, SamplingErrorKind::Api)
            && error.status_code == Some(400)
            && (error.message.contains("encrypted_content")
                || error.message.contains("encrypted content"));
        let quiet_mid_salvage = mid_salvage_continuation
            && (error.kind == SamplingErrorKind::MaxTokensTruncation
                || xai_grok_sampling_types::is_context_length_error(&error.message)
                || (!matches!(
                    error.kind,
                    SamplingErrorKind::Auth | SamplingErrorKind::RateLimited
                ) && !encrypted_content_mismatch
                    && self.estimate_exceeds_error_context_window(&error).await));
        if quiet_mid_salvage {
            self.mark_turn_usage_unaccounted();
            let mut data = crate::sampling::error::terminal_error_data(
                error.message,
                error.status_code,
                SamplingErrorKind::MaxTokensTruncation,
            );
            // Two populations for rollout sizing: either the continuation was unsalvageable at the cap, or the request no longer fit.
            // Unsalvageable means empty or a truncated tool-call tail; the sampler folds both into `MaxTokensTruncation` `terminal_error_data` returns the object shape for `MaxTokensTruncation`.
            // Guard rather than index-assign so a shape change cannot panic here.
            if let Some(obj) = data.as_object_mut() {
                obj.insert(
                    crate::sampling::error::SALVAGE_CAUSE_KEY.to_owned(),
                    serde_json::json!(if error.kind == SamplingErrorKind::MaxTokensTruncation {
                        crate::sampling::error::SALVAGE_CAUSE_EMPTY
                    } else {
                        crate::sampling::error::SALVAGE_CAUSE_OVERFLOW
                    }),
                );
            }
            return Err(acp::Error::internal_error().data(data));
        }

        if self.tool_context.task_output_token_budget.is_some() {
            self.tool_context.fail_task_output_usage_closed();
            let message = format!(
                "budgeted workflow child model request failed; output grant exhausted: {}",
                error.message
            );
            self.log_terminal_failure("output_budget_usage_unknown", error.status_code, &message);
            return Err(acp::Error::internal_error().data(message));
        }
        if self.tool_context.sampler_retry_only_before_output {
            self.mark_turn_usage_unaccounted();
            let message = format!(
                "workflow child model request failed; usage may understate real spend: {}",
                error.message
            );
            self.log_terminal_failure(
                "workflow_child_sampling_failed",
                error.status_code,
                &message,
            );
            return Err(acp::Error::internal_error().data(message));
        }

        // Never compact mid-salvage: the rewrite would drop the continue reminder and split the joined report
        // Genuine overflows already completed truncated in the quiet arm above
        // The remaining mid-salvage kinds (rate limit) take their terminal arms below
        if !mid_salvage_continuation && self.should_compact_on_error(&error).await {
            // SAFETY: `should_compact_on_error` returned true only when `model_metadata.context_window` was Some(>0)
            let cw = error
                .model_metadata
                .as_ref()
                .and_then(|m| m.context_window)
                .expect("should_compact_on_error guarantees context_window");
            {
                let total_tokens = self.chat_state_handle.get_estimated_total_tokens().await;
                let percentage = xai_token_estimation::usage_percentage_u8(total_tokens, cw);

                // Update the in-memory sampling config's `context_window` if the model reported a different value (mirror the legacy path's bookkeeping)
                // merge: overflow-adjust the window, then patch the captured binding
                if self.compaction.context_window_override.is_none()
                    && let Some(new_cw) = std::num::NonZeroU64::new(cw)
                {
                    let adjusted =
                        self.context_window_after_overflow(&request_binding.config, new_cw);
                    self.apply_failure_context(request_binding, Some(adjusted))
                        .await;
                }

                let trigger_info = compaction::AutoCompactTriggerInfo {
                    tokens_used: total_tokens,
                    context_window: cw,
                    percentage,
                    reason_override: None,
                };
                if let Err(e) = self.run_compact_only(trigger_info, false).await {
                    if Self::is_auth_compact_error(&e) {
                        return Err(self.surface_compact_auth_failure(e).await);
                    }
                    return Err(e);
                }
                return Ok(SamplerFailureRecovery::CompactAndResubmit);
            }
        }

        // Telemetry and notification for terminal failures
        // The drainer already recorded `record_error_typed` from the `SamplingEvent::Failed` event
        // Here we send the `RetryState::Failed` notification, which the drainer intentionally skips because it would fire mid-retry
        let detailed_message = if error.kind == SamplingErrorKind::IdleTimeout {
            crate::sampling::error::idle_timeout_user_message(self.inference_idle_timeout.as_secs())
        } else {
            error.message.clone()
        };

        // 2. Encrypted-content mismatch: friendly error, no retry.
        //    Detect via the BadRequest and "encrypted_content" message pattern
        //    (one family of `SamplingError::is_model_bound_history_error`).
        //    Layering (CROSSWIRE-1): the sampler now attempts a strip+retry-once
        //    recovery for this class first; this is the terminal fallback when
        //    that recovery does not land, so the user still gets the friendly
        //    "start a new session" error.
        if encrypted_content_mismatch {
            self.signals_handle()
                .record_error_typed("encrypted_content_mismatch");
            let friendly = "This session's conversation history is incompatible \
                            with the current model. Please start a new session."
                .to_string();
            self.log_terminal_failure("encrypted_content_mismatch", error.status_code, &friendly);
            self.send_xai_notification(XaiSessionUpdate::RetryState(
                crate::extensions::notification::RetryState::Failed {
                    error_type: "encrypted_content_mismatch".to_string(),
                    message: friendly.clone(),
                },
            ))
            .await;
            return Err(acp::Error::invalid_params().data(friendly));
        }

        if matches!(error.kind, SamplingErrorKind::RateLimited) {
            self.log_terminal_failure("rate_limited", error.status_code, &detailed_message);
            self.send_xai_notification(XaiSessionUpdate::RetryState(
                crate::extensions::notification::RetryState::Exhausted {
                    attempts: rate_limit_waits,
                    reason: detailed_message.clone(),
                    is_rate_limited: true,
                },
            ))
            .await;
            let acp_err = acp::Error::new(
                crate::sampling::error::RATE_LIMITED_ERROR_CODE,
                "Rate limited".to_string(),
            )
            .data(detailed_message);
            return Err(acp_err);
        }

        // Auth-401 recovery only applies to refreshable session-token auth (the stable gate, not `creds.auth_type`).
        // A static api-key isn't refreshable, so retrying re-sends the same rejected bearer and 401-loops the turn See `crate::agent::auth_method::session_token_auth_gate`.
        // Recovery authority belongs to the failed request, even after a model switch.
        let (failed_model_id, failed_base_url) = (
            request_binding.config.model.clone(),
            request_binding.config.base_url.clone(),
        );

        // Provider-backed models recover via arm 4c below
        // The provider is resolved before the eligibility check so its warnings stay quiet for a 401 that 4c handles
        let auth_provider =
            if matches!(error.kind, SamplingErrorKind::Auth) || error.status_code == Some(401) {
                self.model_auth_provider(request_binding)
            } else {
                None
            };

        let auth_recovery_eligible = matches!(error.kind, SamplingErrorKind::Auth) && {
            let gate = self.auth_gate(&failed_model_id, &failed_base_url);
            let eligible = gate.active()
                && request_binding
                    .credentials
                    .route
                    .as_ref()
                    .is_none_or(|route| route.provider.allows_session(&failed_base_url));
            // Log the Unknown-BYOK decision (eligible or not) so a session still 401ing shows whether refresh fired
            self.log_auth_gate_unknown("handle_sampling_failure", gate, &failed_base_url);
            if !eligible && auth_provider.is_none() {
                tracing::warn!(
                    session_id = %self.session_info.id.0,
                    is_session_based = gate.is_session_based,
                    model_byok = gate.model_byok.as_ref(),
                    endpoint_is_first_party = gate.endpoint_is_first_party,
                    "auth recovery: sampler 401 not refreshable (api-key auth) — surfacing 401",
                );
                xai_grok_telemetry::unified_log::warn(
                    "auth recovery: sampler 401 not eligible (api-key auth)",
                    Some(self.session_info.id.0.as_ref()),
                    Some(serde_json::json!({
                        "kind": error.kind.as_ref(),
                        "status_code": error.status_code,
                        "is_session_based": gate.is_session_based,
                        "model_byok": gate.model_byok.as_ref(),
                        "endpoint_is_first_party": gate.endpoint_is_first_party,
                    })),
                );
            }
            eligible
        };

        // A provider-backed model is BYOK, so its gate is inactive and the session arm (4b) can't fire; provider recovery (4c) is exclusive
        // Assert it so a future gate change trips here, not double-recovers.
        debug_assert!(
            !(auth_recovery_eligible && auth_provider.is_some()),
            "a provider-backed model must not be session-recovery-eligible"
        );

        // Observability: a 401 that did NOT classify as `Auth` kind bypasses the session arm 4b; only provider-backed models recover (4c)
        // Make that decision visible; it is otherwise indistinguishable from a failed refresh in the unified log
        if !matches!(error.kind, SamplingErrorKind::Auth)
            && error.status_code == Some(401)
            && auth_provider.is_none()
        {
            xai_grok_telemetry::unified_log::warn(
                "auth recovery: sampler 401 not eligible (non-auth error kind)",
                Some(self.session_info.id.0.as_ref()),
                Some(serde_json::json!({
                    "kind": error.kind.as_ref(),
                    "status_code": error.status_code,
                })),
            );
        }

        // Last-resort recovery used to short-circuit on whatever is in memory, so it reported success with the bearer the server had just rejected.
        // That bearer was resubmitted until the turn's retry budget ran out. Recovery already walks disk adoption and the authority first.
        if auth_recovery_eligible && let Some(ref am) = self.auth_manager {
            // Already parked and still credential-less: re-park without a recovery dispatch.
            // A parked turn makes at most one recovery attempt (the pre-park one): each dispatch is up to two counted.
            // IdP attempts and `OidcRefresher` escalates five into a process-wide permanent verdict, so 50 parked cycles must not drive refreshes — the escalation-aware proactive loop owns refresh while parked.
            if park.is_parked() && self.uncharged_401_park_eligible(am, error.credential) {
                return Ok(self.park_uncharged_401(error.credential, true));
            }
            if am
                .try_recover_unauthorized(xai_grok_login::recovery::RecoverySource::Turn)
                .await
            {
                tracing::info!(session_id = %self.session_info.id.0, "auth recovery: sampler 401, recovered, retrying");
                xai_grok_telemetry::unified_log::info(
                    "auth recovery: sampler 401, recovered, retrying",
                    Some(self.session_info.id.0.as_ref()),
                    None,
                );
                self.prepare_bound_sampler_for_turn(request_binding).await;
                return Ok(SamplerFailureRecovery::RefreshAuthAndResubmit {
                    credential: error.credential,
                    store: RecoveredStore::SessionToken,
                });
            }
            tracing::warn!(session_id = %self.session_info.id.0, "auth recovery: sampler 401, refresh failed");
            // `park_enabled` makes a kill-switch flip observable; `credential`
            // distinguishes a Sent/Unknown refusal from a remedy refusal.
            xai_grok_telemetry::unified_log::warn(
                "auth recovery: sampler 401, refresh failed",
                Some(self.session_info.id.0.as_ref()),
                Some(serde_json::json!({
                    "park_enabled": self.uncharged_401_park_enabled,
                    "credential": error.credential,
                })),
            );
            // The 401 says nothing about the missing credential: park instead of failing the turn.
            // Do not add `prepare_sampler_for_turn` here — a prepare's refresh would count against the shared escalation budget.
            if self.uncharged_401_park_eligible(am, error.credential) {
                return Ok(self.park_uncharged_401(error.credential, false));
            }
        }

        // 4c. Auth failure or bare 401 on a provider-backed model (gateway 401s can classify under other error kinds).
        if let Some(ref provider) = auth_provider
            && self
                .try_provider_401_recovery(provider, request_binding)
                .await
        {
            self.prepare_bound_sampler_for_turn(request_binding).await;
            return Ok(SamplerFailureRecovery::RefreshAuthAndResubmit {
                credential: error.credential,
                store: RecoveredStore::AuthProvider,
            });
        }

        // 4d. Bounded resubmit, after the auth arms, before the terminal paths.
        //     Budgeted workflow children stay terminal (guards above)
        if transient_retry_eligible(&error) && transient.enabled {
            if transient.budget_remaining(transient_retry_window(self.inference_idle_timeout)) {
                // Count intercepted attempts; section 5 sees only the final one.
                if matches!(error.kind, SamplingErrorKind::IdleTimeout) {
                    self.signals_handle().record_idle_timeout();
                }
                return Ok(SamplerFailureRecovery::RetryTransient {
                    kind: error.kind,
                    status_code: error.status_code,
                });
            }
            xai_grok_telemetry::unified_log::error(
                "shell.turn.transient_retry_exhausted",
                Some(self.session_info.id.0.as_ref()),
                Some(serde_json::json!({
                    "kind": error.kind.as_ref(),
                    "status_code": error.status_code,
                    "step_retries_used": transient.step_attempts,
                    "prompt_retries_used": transient.prompt_attempts,
                    "episode_elapsed_ms": transient
                        .episode_start
                        .map_or(0, |s| s.elapsed().as_millis() as u64),
                    "max_retries":
                        transient_display_ceiling(transient.step_attempts, transient.prompt_attempts),
                })),
            );
        }

        // 5. Idle timeout: record it; the generic notification and the fatal error follow.
        if matches!(error.kind, SamplingErrorKind::IdleTimeout) {
            self.signals_handle().record_idle_timeout();
        }

        // 5b.
        // Empty response: log structured context for debugging.
        // The model completed the stream but produced no visible content This is common with reasoning-heavy models after a successful tool call Log the full context so this is diagnosable from telemetry.
        if matches!(error.kind, SamplingErrorKind::EmptyResponse) {
            if let Some(ref ctx) = error.empty_response_context {
                tracing::warn!(
                    empty_response = true,
                    empty_reason = ctx.reason.as_ref(),
                    had_reasoning = ctx.had_reasoning,
                    content_len = ctx.content_len,
                    tool_call_count = ctx.tool_call_count,
                    completion_tokens = ctx.completion_tokens.unwrap_or(0),
                    reasoning_tokens = ctx.reasoning_tokens.unwrap_or(0),
                    finish_reason = ctx.finish_reason_str(),
                    first_choice_seen = ctx.first_choice_seen,
                    model = %ctx.model,
                    "empty response after retries exhausted: {reason}",
                    reason = ctx.reason,
                );
                // Stamp the doomloop magnitude onto the out-of-band capture
                // `streaming_partial.json` then records reasoning-token volume even when the reasoning text itself was clipped at the byte cap
                // This runs on the turn loop before the turn-end take, so the counts are included when the capture is uploaded
                {
                    let mut cap = self.streaming_turn_capture.lock();
                    cap.reasoning_tokens = ctx.reasoning_tokens;
                    cap.completion_tokens = ctx.completion_tokens;
                    cap.finish_reason = ctx.finish_reason.clone();
                    cap.empty_reason = Some(ctx.reason.as_ref().to_owned());
                }
            }
            self.signals_handle().record_error_typed("empty_response");
        }

        // 5c and 5d. Auth diagnostics for sampling failures.
        let auth_mode = self
            .auth_manager
            .as_ref()
            .and_then(|am| am.current_or_expired())
            .map(|a| a.auth_mode)
            .unwrap_or(xai_grok_login::AuthMode::ApiKey);
        let auth_mode_str = format!("{auth_mode:?}");
        let client_version = xai_grok_version::VERSION;

        // 5c. Legacy WebLogin auth: always show a deprecation message regardless of error type.
        if auth_mode == xai_grok_login::AuthMode::WebLogin {
            let msg = format!(
                "{detailed_message}\n\n\
                 You are using a deprecated authentication method (WebLogin).\n\
                 This auth method is no longer supported and will cause errors.\n\n\
                 To fix: run `grok update`, then `grok logout`, then `grok login` to re-authenticate with OAuth2.\n\n\
                 Version: {client_version}"
            );
            self.log_terminal_failure("legacy_auth", error.status_code, &msg);
            self.send_xai_notification(XaiSessionUpdate::RetryState(
                crate::extensions::notification::RetryState::Failed {
                    error_type: "legacy_auth".to_string(),
                    message: msg.clone(),
                },
            ))
            .await;
            return Err(acp::Error::internal_error().data(msg));
        }

        // 5d. Enriched error for 404 model-not-found and 401 auth errors.
        //     Includes auth mode, client version, and available models.
        let is_model_404 =
            error.status_code == Some(404) && detailed_message.contains("does not exist");
        let is_auth_401 =
            error.status_code == Some(401) || matches!(error.kind, SamplingErrorKind::Auth);

        let detailed_message = if is_model_404 || is_auth_401 {
            let current_model = self
                .chat_state_handle
                .get_sampling_config()
                .await
                .map(|c| c.model)
                .unwrap_or_else(|| "unknown".to_string());

            let available: Vec<String> = self
                .models_manager
                .models()
                .values()
                .map(|m| m.model.clone())
                .collect();

            let mut msg = format!("{detailed_message}\n");
            msg.push_str(&format!("\n  Model:     {current_model}"));
            msg.push_str(&format!("\n  Auth:      {auth_mode_str}"));
            if let Some(ref provider) = auth_provider {
                msg.push_str(&format!(
                    "\n  Provider:  [auth_provider.{}] (check the provider command and the debug log)",
                    provider.name
                ));
            }
            msg.push_str(&format!("\n  Version:   {client_version}"));
            if available.is_empty() {
                msg.push_str("\n  Available: (none)");
            } else {
                msg.push_str(&format!("\n  Available: {}", available.join(", ")));
            }

            if is_model_404 && !available.iter().any(|m| m == &current_model) {
                msg.push_str(&format!(
                    "\n\n  '{}' is not in your available models.",
                    current_model
                ));
                msg.push_str("\n  Switch models with /model or start a new session.");
            }

            msg
        } else {
            detailed_message
        };

        // Generic terminal error.
        // Tag context-window overflow distinctly so the pager can collapse it into one actionable prompt.
        // Structured size code first, message text as fallback — same order as the compaction classifiers.
        let error_type = if error
            .error_code
            .as_ref()
            .is_some_and(xai_grok_sampling_types::ApiErrorCode::is_size_overflow)
            || xai_grok_sampling_types::is_context_length_error(&error.message)
        {
            crate::extensions::notification::CONTEXT_LENGTH_ERROR_TYPE
        } else {
            error.kind.as_ref()
        };
        let (error_type, detailed_message) = match self.auth_manager.as_ref() {
            Some(auth_manager) if error_type == "auth" => self.apply_auth_remedy(
                &auth_manager.auth_remedy(),
                detailed_message,
                error.status_code,
            ),
            _ => (error_type, detailed_message),
        };
        self.log_terminal_failure(error_type, error.status_code, &detailed_message);
        self.send_xai_notification(XaiSessionUpdate::RetryState(
            crate::extensions::notification::RetryState::Failed {
                error_type: error_type.to_string(),
                message: detailed_message.clone(),
            },
        ))
        .await;
        Err(
            acp::Error::internal_error().data(crate::sampling::error::terminal_error_data(
                detailed_message,
                error.status_code,
                error.kind,
            )),
        )
    }

    /// The window after a server overflow at `server_window`: a selection that fits stays, a larger one is cleared.
    pub(in crate::session) fn context_window_after_overflow(
        &self,
        cfg: &xai_grok_sampling_types::SamplingConfig,
        server_window: std::num::NonZeroU64,
    ) -> std::num::NonZeroU64 {
        let selection = crate::session::handle::load_context_window_selection(
            &self.compaction.context_window_selection,
        );
        let Some(selection) = selection.filter(|selection| *selection == cfg.context_window) else {
            return server_window;
        };
        if selection <= server_window {
            return selection;
        }

        self.compaction
            .context_window_selection
            .store(0, std::sync::atomic::Ordering::Relaxed);

        // The summary and clients key models by catalog id, not by the routing slug `cfg.model` may hold
        let model_id = self
            .models_manager
            .catalog_key(&cfg.model)
            .unwrap_or_else(|| acp::ModelId::new(cfg.model.clone()));
        let agent_name = self.agent.borrow().definition().name.clone();
        let _ = self
            .notifications
            .persistence_tx
            .send(PersistenceMsg::CurrentModel {
                model_id: model_id.clone(),
                agent: PersistedAgent::Named(agent_name),
                reasoning_effort: None,
                context_window: Some(None),
            });

        self.send_xai_notification_transient(XaiSessionUpdate::model_changed(
            model_id.0.to_string(),
            cfg.reasoning_effort.map(|effort| effort.to_string()),
            None,
        ));
        server_window
    }

    async fn wait_for_stream_drain(
        &self,
        request_id: &xai_grok_sampler::RequestId,
        stream_drained_rx: tokio::sync::oneshot::Receiver<()>,
        timeout_message: &'static str,
    ) -> StreamDrainOutcome {
        let outcome = stream_drain_outcome(stream_drained_rx).await;
        if outcome == StreamDrainOutcome::TimedOut {
            self.mark_stream_drain_timed_out(request_id);
            tracing::warn!("{timeout_message}");
        }
        outcome
    }

    #[cfg(test)]
    pub(super) async fn observe_outer_bound_build(
        &self,
        request: &ConversationRequest,
        binding: &xai_chat_state::RequestTransportBinding,
    ) {
        tests::observe_outer_bound_build(self, request, binding).await;
    }

    /// Drive one turn through the sampler, pacing a subagent's 429s via `budget`.
    /// `Parked` resubmits skip every refresh-driving prepare (see the re-park arm);
    /// the wire bearer comes from the live resolver at send time.
    pub(crate) async fn run_turn_via_sampler(
        self: &Arc<Self>,
        request: ConversationRequest,
        binding: xai_chat_state::RequestTransportBinding,
        budget: &mut RateLimitWaitBudget,
        transient: TransientRetryState,
        mid_salvage_continuation: bool,
        park: TurnParkState,
    ) -> Result<SamplerTurnOutcome, acp::Error> {
        self.run_turn_via_sampler_core(
            request,
            binding,
            budget,
            transient,
            mid_salvage_continuation,
            park,
            false,
        )
        .await
        .map(|(outcome, _)| outcome)
    }

    pub(super) async fn run_primary_turn_via_sampler(
        self: &Arc<Self>,
        request: ConversationRequest,
        binding: xai_chat_state::RequestTransportBinding,
        budget: &mut RateLimitWaitBudget,
        transient: TransientRetryState,
        mid_salvage_continuation: bool,
        park: TurnParkState,
    ) -> Result<(SamplerTurnOutcome, Option<PrimaryNativeReceipt>), acp::Error> {
        self.run_turn_via_sampler_core(
            request,
            binding,
            budget,
            transient,
            mid_salvage_continuation,
            park,
            true,
        )
        .await
    }

    async fn run_turn_via_sampler_core(
        self: &Arc<Self>,
        request: ConversationRequest,
        mut binding: xai_chat_state::RequestTransportBinding,
        budget: &mut RateLimitWaitBudget,
        transient: TransientRetryState,
        mid_salvage_continuation: bool,
        park: TurnParkState,
        primary: bool,
    ) -> Result<(SamplerTurnOutcome, Option<PrimaryNativeReceipt>), acp::Error> {
        self.check_turn_account()?;
        // Per-turn auth refresh + sampler config push. Mirrors
        // `prepare_chat_completion(false)` from the legacy path.
        let mut prepared_config = if park.is_parked() {
            None
        } else {
            Some(self.prepare_bound_sampler_for_turn(&mut binding).await)
        };

        self.check_turn_account()?;
        if !budget.can_wait() {
            // Nothing will send this request a second time, so move it into the sampler instead of deep-cloning the whole message history on every main-session turn
            return match self
                .submit_turn_request_core(request, &binding, prepared_config, primary)
                .await
            {
                Ok(outcome) => Ok(outcome),
                Err(info) => self
                    .recover_from_sampling_failure(
                        info,
                        &mut binding,
                        budget,
                        transient,
                        mid_salvage_continuation,
                        park,
                    )
                    .await
                    .map(|outcome| (outcome, None)),
            };
        }

        loop {
            match self
                .submit_turn_request_core(
                    request.clone(),
                    &binding,
                    prepared_config.take(),
                    primary,
                )
                .await
            {
                Ok(outcome) => {
                    budget.record_submission_accepted();
                    return Ok(outcome);
                }
                Err(info) => {
                    let decision = budget.decide(&info);
                    let RateLimitWaitDecision::Wait { attempt, backoff } = decision else {
                        self.log_rate_limit_budget_spent(decision, &info);
                        return self
                            .recover_from_sampling_failure(
                                info,
                                &mut binding,
                                budget,
                                transient,
                                mid_salvage_continuation,
                                park,
                            )
                            .await
                            .map(|outcome| (outcome, None));
                    };
                    self.notify_rate_limit_wait(attempt, budget, backoff).await;
                    // Esc cancels a turn by aborting its task, so this await point is itself the cancellation point; no select needed
                    sleep(backoff).await;
                    // A token can expire across minutes of accumulated waits
                    // (parked turns skip it — see `run_turn_via_sampler`).
                    self.check_turn_account()?;
                    if !park.is_parked() {
                        prepared_config =
                            Some(self.prepare_bound_sampler_for_turn(&mut binding).await);
                    }
                    self.turn_phases.record_sampling_retries(1);
                }
            }
        }
    }

    async fn submit_turn_request(
        self: &Arc<Self>,
        request: ConversationRequest,
        binding: &xai_chat_state::RequestTransportBinding,
        prepared_config: Option<SamplingConfig>,
    ) -> Result<SamplerTurnOutcome, xai_grok_sampler::SamplingErrorInfo> {
        self.submit_turn_request_core(request, binding, prepared_config, false)
            .await
            .map(|(outcome, _)| outcome)
    }

    async fn submit_turn_request_core(
        self: &Arc<Self>,
        mut request: ConversationRequest,
        binding: &xai_chat_state::RequestTransportBinding,
        prepared_config: Option<SamplingConfig>,
        primary: bool,
    ) -> Result<
        (SamplerTurnOutcome, Option<PrimaryNativeReceipt>),
        xai_grok_sampler::SamplingErrorInfo,
    > {
        let mut primary_receipt = None;
        let phase = self.turn_phases.current_generation();
        let request_id = xai_grok_sampler::RequestId::random();
        let native_turn = self.current_turn_number.get();
        self.turn_phases.record_sampling_request();
        let _sampling_phase = self.turn_phases.begin_sampling();
        let stream_drained_rx = {
            let (tx, rx) = tokio::sync::oneshot::channel();
            self.turn_stream_drained.lock().insert(
                request_id.clone(),
                crate::session::acp_session::StreamOwnership {
                    generation: self.turn_phases.current_generation(),
                    waiter: Some(tx),
                },
            );
            rx
        };

        let request_id_str = request_id.as_str().to_string();
        let collected = {
            let gate_span = region!("turn.sampling_gate", Parent::Inherit);
            let _permit = acquire_subagent_sampling_permit(&self.sampling_gate).await;
            gate_span.close();
            let sampling_span = region!("turn.sampling", Parent::Inherit);
            // The sampler task has no tracing ancestor; this parents its HTTP span under the region
            // without holding it open.
            request.traceparent = xai_grok_otel::span_traceparent(sampling_span.span());
            let sampler_config = match prepared_config {
                Some(config) => config,
                None => self.turn_sampler_config_from_binding(binding).await,
            };
            let native = if sampler_config.api_backend == xai_grok_sampler::ApiBackend::Messages {
                match tokio::time::timeout(std::time::Duration::from_secs(5), async {
                    if primary {
                        self.chat_state_handle
                            .begin_native_primary_capture(
                                self.session_id_string(),
                                request_id.as_str().to_owned(),
                                native_turn,
                                request.native_eligible_inputs.clone(),
                            )
                            .await
                    } else {
                        self.chat_state_handle
                            .begin_native_capture_with_identity(
                                self.session_id_string(),
                                request_id.as_str().to_owned(),
                                native_turn,
                                request.native_eligible_inputs.clone(),
                            )
                            .await
                    }
                })
                .await
                {
                    Ok(Ok(lease)) => Some(lease),
                    Ok(Err(reason)) => {
                        tracing::debug!(?reason, "passive native capture unavailable");
                        None
                    }
                    Err(_) => {
                        tracing::warn!("passive native capture lease timed out");
                        None
                    }
                }
            } else {
                None
            };
            match native {
                Some(lease) => {
                    if primary {
                        primary_receipt = Some(PrimaryNativeReceipt {
                            lease: lease.clone(),
                            phase,
                        });
                    }
                    self.sampler_handle
                        .submit_and_collect_with_native_capture(
                            request_id.clone(),
                            request,
                            sampler_config,
                            lease,
                        )
                        .await
                }
                None => {
                    self.sampler_handle
                        .submit_and_collect_with_config(request_id.clone(), request, sampler_config)
                        .await
                }
            }
        };
        let terminal_event_queued = collected.terminal_event_queued;
        let recovery_attempts = collected.doom_loop_recovery_attempts;
        let recovery_attempt_count = u32::try_from(recovery_attempts.len()).unwrap_or(u32::MAX);
        {
            // Cancel clears ownership before resetting the tally
            // Holding the ownership lock through reconciliation makes that boundary atomic
            // Either metadata lands before cancel and is then cleared, or cancel wins and this stale result cannot rebook the next turn
            let ownership = self.turn_stream_drained.lock();
            let counted = crate::session::doom_loop_telemetry::reconcile_request_metadata(
                &mut self.doom_loop_turn_tally.lock(),
                ownership.contains_key(&request_id),
                &request_id_str,
                &collected.doom_loop_signals,
                &recovery_attempts,
            );
            for (triggers, aborted_at_chunk) in counted {
                self.signals_handle()
                    .record_doom_loop_recovery_attempt(triggers, aborted_at_chunk);
            }
        }
        match collected.result {
            Ok((response, metrics)) => {
                // Current span is the turn span (this fn is inline-awaited from process_conversation_turn, no own #[instrument])
                let span = tracing::Span::current();
                span.record("request_id", request_id_str.as_str());
                if let Some(ttft) = metrics.time_to_first_token_ms {
                    span.record("ttft_ms", ttft as i64);
                }
                if metrics.attempts > 0 {
                    span.record("attempt", i64::from(metrics.attempts));
                }
                // A rewind/cancel clears ownership and drops the waiter
                // Do not commit that pre-boundary success or its metrics onto the restored turn
                // A real timeout remains fail-open
                if terminal_event_queued {
                    let _drain_span = region!("turn.stream_drain_barrier", Parent::Inherit);
                    if self
                        .wait_for_stream_drain(
                            &request_id,
                            stream_drained_rx,
                            "stream-drain barrier timed out; proceeding to emit tool calls",
                        )
                        .await
                        == StreamDrainOutcome::Revoked
                    {
                        return Err(revoked_sampling_info());
                    }
                } else if !self.turn_stream_drained.lock().contains_key(&request_id) {
                    return Err(revoked_sampling_info());
                }

                // The awaited result is authoritative for successful-request accounting once the request survives the turn boundary
                self.record_api_request_time();
                self.signals_handle()
                    .record_inference_metrics(metrics.clone());
                let confident_triggers = self
                    .doom_loop_recovery
                    .map(|policy| policy.confident_triggers(&response.doom_loop_signals))
                    .unwrap_or_default();
                if recovery_attempt_count > 0 && !confident_triggers.is_empty() {
                    let should_record = {
                        // Take the ownership lock, then the tally lock, the same order cancel uses to clear ownership and reset the tally
                        let ownership = self.turn_stream_drained.lock();
                        if ownership.contains_key(&request_id) {
                            let mut tally = self.doom_loop_turn_tally.lock();
                            let inserted = tally.mark_accepted_request(&request_id_str);
                            if inserted {
                                tally.merge_recovery_triggers(&confident_triggers);
                            }
                            inserted
                        } else {
                            false
                        }
                    };
                    if should_record {
                        self.signals_handle()
                            .record_doom_loop_accepted_after_budget(confident_triggers);
                    }
                }
                // A queued terminal event already released ownership when it was acknowledged above
                // Without one, release ownership after authoritative metadata accounting
                if !terminal_event_queued {
                    self.turn_stream_drained.lock().remove(&request_id);
                }
                Ok((
                    SamplerTurnOutcome::Response(Box::new(response), Box::new(metrics)),
                    primary_receipt,
                ))
            }
            Err(rich_err) => {
                // Detector labels are already merged from the awaited result.
                // Wait briefly for the UI/error event rail, then fail open so a stuck drainer cannot prevent recovery or turn teardown
                let original = xai_grok_sampler::SamplingErrorInfo::from(&rich_err);
                let outcome = if terminal_event_queued {
                    self.wait_for_stream_drain(
                        &request_id,
                        stream_drained_rx,
                        "failed-event drain barrier timed out; continuing recovery",
                    )
                    .await
                } else if self
                    .turn_stream_drained
                    .lock()
                    .remove(&request_id)
                    .is_some()
                {
                    StreamDrainOutcome::Acknowledged
                } else {
                    StreamDrainOutcome::Revoked
                };
                Err(error_after_stream_drain(outcome, original))
            }
        }
    }

    async fn recover_from_sampling_failure(
        self: &Arc<Self>,
        info: xai_grok_sampler::SamplingErrorInfo,
        binding: &mut xai_chat_state::RequestTransportBinding,
        budget: &RateLimitWaitBudget,
        transient: TransientRetryState,
        mid_salvage_continuation: bool,
        park: TurnParkState,
    ) -> Result<SamplerTurnOutcome, acp::Error> {
        // Single funnel for every sampler-call failure.
        super::turn::record_failed_sample_on_turn_span(&tracing::Span::current(), info.kind);
        match self
            .handle_sampling_failure(
                info,
                binding,
                budget.attempts_used(),
                transient,
                mid_salvage_continuation,
                park,
            )
            .await?
        {
            SamplerFailureRecovery::CompactAndResubmit => {
                Ok(SamplerTurnOutcome::CompactAndResubmit)
            }
            SamplerFailureRecovery::RefreshAuthAndResubmit { credential, store } => {
                Ok(SamplerTurnOutcome::RefreshAuthAndResubmit { credential, store })
            }
            SamplerFailureRecovery::RetryTransient { kind, status_code } => {
                Ok(SamplerTurnOutcome::RetryTransient { kind, status_code })
            }
        }
    }

    /// Mirror the auth-retry path's `RetryState::Retrying` marker so the paced wait is observable to the client.
    async fn notify_rate_limit_wait(
        &self,
        attempt: u32,
        budget: &RateLimitWaitBudget,
        backoff: Duration,
    ) {
        // Debug, not warn: a burst of subagents would otherwise flood the log.
        tracing::debug!(
            attempt,
            delay_ms = backoff.as_millis() as u64,
            "subagent turn rate limited; waiting for sampling capacity"
        );
        // Per-wait unified-log marker so each pause is visible in session logs like auth backoff
        // The terminal give-up alone (the `subagent_rate_limit_exhausted` marker) is not enough
        xai_grok_telemetry::unified_log::info(
            "shell.turn.subagent_rate_limit_backoff",
            Some(self.session_info.id.0.as_ref()),
            Some(serde_json::json!({
                "attempt": attempt,
                "max_attempts": budget.max_attempts(),
                "delay_ms": backoff.as_millis() as u64,
            })),
        );
        // Whole seconds with a one-second floor: a sub-second jittered wait would otherwise render as "waiting 0s"
        let announced = Duration::from_secs(backoff.as_secs_f64().round().max(1.0) as u64);
        self.send_xai_notification(XaiSessionUpdate::RetryState(
            crate::extensions::notification::RetryState::Retrying {
                attempt,
                max_retries: budget.max_attempts(),
                reason: format!(
                    "Too many requests in flight; waiting {} before trying again",
                    human_duration(announced)
                ),
                error_type: None,
            },
        ))
        .await;
    }

    fn log_rate_limit_budget_spent(
        &self,
        decision: RateLimitWaitDecision,
        error: &xai_grok_sampler::SamplingErrorInfo,
    ) {
        let RateLimitWaitDecision::BudgetSpent { attempts, limit } = decision else {
            return;
        };
        tracing::warn!(
            attempts,
            cause = limit.as_ref(),
            retry_after_secs = ?error.retry_after_secs,
            "subagent stopped waiting out rate limits; failing the turn"
        );
        xai_grok_telemetry::unified_log::warn(
            "shell.turn.subagent_rate_limit_exhausted",
            Some(self.session_info.id.0.as_ref()),
            Some(serde_json::json!({
                "attempts": attempts,
                "cause": limit.as_ref(),
                "retry_after_secs": error.retry_after_secs,
                "status_code": error.status_code,
            })),
        );
    }

    /// Proactively refresh the auth token if near expiry.
    /// Session-token path is best-effort: on success, update credentials and return.
    /// On failure, do not fall through to the JWT/config.toml branch when the session gate was active; that path is for BYOK JWTs only.
    pub(crate) async fn refresh_token_if_expired(&self) {
        let Some(mut captured) = self.chat_state_handle.capture_transport_binding().await else {
            return;
        };
        self.refresh_token_if_expired_from_binding(&mut captured)
            .await;
    }

    pub(super) async fn refresh_token_if_expired_from_binding(
        &self,
        captured: &mut xai_chat_state::RequestTransportBinding,
    ) {
        #[cfg(test)]
        tests::record_binding_refresh(
            "preflight",
            &captured.config.model,
            &captured.config.base_url,
        );
        if let Some(ref am) = self.auth_manager {
            let creds = captured.credentials.clone();
            // Gate on the stable classifier, not `creds.auth_type`; this also heals a transient `ApiKey` flip by writing the refreshed token into `creds.api_key` below
            // See `crate::agent::auth_method::session_token_auth_gate`
            let (model_id, base_url) = (
                captured.config.model.clone(),
                captured.config.base_url.clone(),
            );
            // Same condition as the seed guard above, so without this the re-seed puts the key back.
            if self.auth_gate(&model_id, &base_url).active()
                && creds
                    .route
                    .as_ref()
                    .is_none_or(|route| route.provider.allows_session(&base_url))
                && ActiveAuthBackend::default().is_xai_authority()
            {
                match am.get_valid_token().await {
                    Ok(key) => {
                        if self.check_turn_account().is_err() {
                            return;
                        }
                        if creds.api_key.as_deref() != Some(&key) {
                            self.chat_state_handle
                                .patch_api_key(captured.clone(), Some(key.clone()))
                                .await;
                        }
                        captured.credentials.api_key = Some(key);
                        // Re-enable auth-suppressed compact; waiting for a 200 deadlocks over-window
                        self.clear_auth_compact_suppression();
                        return;
                    }
                    Err(e) => {
                        // Session path applied and failed
                        // Never fall through to JWT/config.toml reload (that branch is BYOK-only)
                        // Hard-expired: strip the chat-state seed so default headers cannot carry a dead AT (resolver is wire-valid only)
                        let hard_expired = !am.has_usable_token();
                        if hard_expired && creds.api_key.is_some() {
                            self.chat_state_handle
                                .patch_api_key(captured.clone(), None)
                                .await;
                            captured.credentials.api_key = None;
                        }
                        tracing::warn!(
                            error = %e,
                            hard_expired,
                            model = %model_id,
                            "auth: preflight get_valid_token failed"
                        );
                        xai_grok_telemetry::unified_log::warn(
                            "auth.preflight.refresh_failed",
                            Some(self.session_info.id.0.as_ref()),
                            Some(serde_json::json!({
                                "error": format!("{e}"),
                                "hard_expired": hard_expired,
                                "model": model_id,
                            })),
                        );
                        return;
                    }
                }
            }
        } else {
            xai_grok_telemetry::unified_log::debug(
                "token refresh skipped: no auth manager",
                Some(self.session_info.id.0.as_ref()),
                None,
            );
        }

        // JWT from config.toml: a separate mechanism for BYOK tokens
        use xai_grok_login::{is_jwt_expired_or_near, parse_jwt_expiration};

        const REFRESH_THRESHOLD: chrono::Duration = chrono::Duration::minutes(5);

        let current_key = captured.credentials.api_key.clone();
        let current_model_id = captured.config.model.clone();

        // Provider-backed models mint and refresh here so `resolve_credentials` stays cache-only
        let provider = self.model_auth_provider(captured);
        let command = captured.credentials.route.as_ref().is_some_and(|route| {
            route.provider.auth_method == xai_grok_shell_base::provider::AuthMethod::ExecCommand
        });
        if let Some(provider) = provider
            && (!provider.requires_reload() || Self::uses_command(captured))
            && provider.permits(&current_model_id, &captured.config.base_url)
        {
            if let Some(new_key) = self
                .refresh_provider_token_pre_turn(
                    &provider,
                    current_key.as_deref(),
                    &current_model_id,
                    captured,
                )
                .await
            {
                captured.credentials.api_key = Some(new_key);
                return;
            }
            if !command || provider.cached_token().is_some() {
                return;
            }
        }
        if command {
            self.chat_state_handle
                .patch_api_key(captured.clone(), None)
                .await;
            captured.credentials.api_key = None;
            return;
        }

        let Some(ref key) = current_key else { return };

        if !is_jwt_expired_or_near(key, REFRESH_THRESHOLD) {
            if let Some(exp) = parse_jwt_expiration(key) {
                let remaining_secs = (exp - chrono::Utc::now()).num_seconds();
                tracing::debug!(
                    model = %current_model_id,
                    remaining_secs,
                    "JWT token valid, no refresh needed"
                );
            } else {
                tracing::debug!(
                    model = %current_model_id,
                    key_len = key.len(),
                    "Token is not a JWT, expiry-based refresh not applicable"
                );
            }
            return;
        }

        // is_jwt_expired_or_near(true) guarantees parse_jwt_expiration is Some
        let remaining_secs =
            parse_jwt_expiration(key).map_or(0, |exp| (exp - chrono::Utc::now()).num_seconds());
        tracing::info!(
            model = %current_model_id,
            remaining_secs,
            "JWT near expiry, refreshing from config.toml"
        );

        let Some(new_key) = self.reload_api_key_from_config(&current_model_id) else {
            return; // specific failure already logged
        };

        if key == &new_key {
            tracing::warn!(
                model = %current_model_id,
                "Config.toml returned same token (not yet rotated by external process?)"
            );
            return;
        }

        let new_remaining_secs = parse_jwt_expiration(&new_key)
            .map_or(0, |exp| (exp - chrono::Utc::now()).num_seconds());
        tracing::info!(
            model = %current_model_id,
            new_remaining_secs,
            key_len = new_key.len(),
            "Refreshed API token from config.toml"
        );

        self.apply_reloaded_api_key(captured, new_key.clone()).await;
        captured.credentials.api_key = Some(new_key);
    }

    async fn apply_reloaded_api_key(
        &self,
        captured: &xai_chat_state::RequestTransportBinding,
        new_key: String,
    ) {
        #[cfg(test)]
        {
            let probe = BYOK_WRITE_PROBE.with(|probe| probe.borrow_mut().take());
            if let Some(binding) = probe {
                self.chat_state_handle
                    .install_transport_binding(binding)
                    .await;
            }
        }
        self.set_chat_api_key(new_key, captured).await;
    }

    async fn reload_captured_api_key(&self, captured: &xai_chat_state::RequestTransportBinding) {
        let Some(new_key) = self.reload_api_key_from_config(&captured.config.model) else {
            return;
        };
        self.apply_reloaded_api_key(captured, new_key).await;
    }

    fn reload_api_key_from_config(&self, current_model_id: &str) -> Option<String> {
        let raw_config = crate::config::LoadedConfig::load()
            .map_err(|e| tracing::warn!(error = %e, "Failed to reload config"))
            .ok()?;

        let config = crate::agent::config::Config::from_loaded_config(&raw_config)
            .map_err(|e| tracing::warn!(error = %e, "Failed to parse reloaded config.toml"))
            .ok()?;

        let config_model = config
            .config_models
            .iter()
            .find(|(k, v)| v.model.as_deref().unwrap_or(k.as_str()) == current_model_id)
            .map(|(_, v)| v);

        let Some(model) = config_model else {
            tracing::warn!(
                model = %current_model_id,
                available = ?config.config_models.keys().collect::<Vec<_>>(),
                "Model not found in config.toml [model.*]"
            );
            return None;
        };

        let key = crate::agent::config::first_own_credential(
            model.api_key.as_deref(),
            model.env_key.as_ref(),
        );

        if key.is_none() {
            tracing::warn!(
                model = %current_model_id,
                env_key = ?model.env_key,
                "No api_key or env_key resolved for model"
            );
        }

        key
    }

    /// Propagate the model-reported token usage from a turn response into chat state, the per-prompt usage ledger, and per-turn signals.
    /// Without it `state.total_tokens` would stay frozen at the `estimate_conversation_tokens` seed from `ChatState::new`.
    /// Resetting `estimated_tokens_since_model = 0` here also keeps the preflight-overflow guard accurate against the next turn's tool-result deltas.
    pub(crate) fn record_response_token_usage(
        &self,
        response: &ConversationResponse,
        api_duration_ms: Option<u64>,
    ) {
        if let Some(ref u) = response.usage {
            self.tool_context
                .record_task_model_output(u64::from(u.completion_tokens));
            self.chat_state_handle
                .record_token_usage(u64::from(u.total_tokens));
            self.chat_state_handle.record_last_turn_usage(u.clone());
            self.chat_state_handle.record_model_call_usage(
                response.assistant().and_then(|a| a.model_id.clone()),
                u.clone(),
                api_duration_ms,
                response.cost_usd_ticks,
            );
            self.signals_handle()
                .record_token_usage(u.completion_tokens, u.reasoning_tokens);
        } else if self.tool_context.task_output_token_budget.is_some() {
            self.tool_context.fail_task_output_usage_closed();
            self.chat_state_handle
                .mark_usage_incomplete_nowait(true, true);
        } else if self.tool_context.sampler_retry_only_before_output {
            self.chat_state_handle
                .mark_usage_incomplete_nowait(true, true);
        }
        // TODO: a `None` usage outside these contexts is left unmarked, so a genuine mid-turn omission understates spend with no incomplete flag
    }

    /// Persist one response's items without re-estimating model output when provider usage already includes it.
    #[cfg(test)]
    pub(super) async fn record_response_items(
        &self,
        items: Vec<ConversationItem>,
        usage_reported: bool,
    ) {
        let head = self.chat_state_handle.capture_turn_snapshot().await.unwrap().head;
        self.record_attempt_response(items, usage_reported, self.turn_report.epoch(), head)
            .await.expect("response owner available");
    }

    pub(super) async fn record_attempt_response(
        &self,
        items: Vec<ConversationItem>,
        usage_reported: bool,
        epoch: TurnEpoch,
        head: xai_chat_state::TurnHead,
    ) -> Result<(), acp::Error> {
        let stop = {
            let state = self.state.lock().await;
            let task = state.running_task.as_ref();
            if epoch != self.turn_report.epoch() || task.is_some_and(|task| task.epoch != epoch) {
                let cancelled = tokio_util::sync::CancellationToken::new();
                cancelled.cancel();
                cancelled
            } else {
                task.map(|task| task.cancellation.clone()).unwrap_or_default()
            }
        };
        let messages = items.iter().filter(|item| matches!(item, ConversationItem::Assistant(_))).count();
        let accepted = self.chat_state_handle
            .push_attempt_response_status(items, usage_reported, head, stop)
            .await.ok_or_else(|| acp::Error::internal_error().data("response owner unavailable"))?;
        if !accepted {
            return Err(crate::sampling::error::local_error(
                "stale_search_response",
                "The turn was cancelled or its history changed before tool search finished.",
            ));
        }
        for _ in 0..messages {
            self.signals_handle().record_assistant_message();
        }
        Ok(())
    }
    pub(super) async fn resolve_primary_native(
        &self,
        receipt: Option<PrimaryNativeReceipt>,
        decision: xai_chat_state::persistence::native::NativePrimaryDecision,
    ) {
        use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
        let Some(receipt) = receipt else {
            return;
        };
        if receipt.phase != self.turn_phases.current_generation() {
            receipt.lease.unavailable(NativeUnavailable::Cancelled);
            return;
        }
        match tokio::time::timeout(
            std::time::Duration::from_secs(6),
            self.chat_state_handle
                .resolve_native_primary(receipt.lease.clone(), decision),
        )
        .await
        {
            Ok(Ok(_)) => {}
            Ok(Err(reason)) => {
                receipt.lease.unavailable(reason);
                tracing::warn!(?reason, "native primary resolution unavailable");
            }
            Err(_) => {
                receipt.lease.unavailable(NativeUnavailable::Indeterminate);
                tracing::warn!("native primary resolution acknowledgement timed out");
            }
        }
    }
}

/// Per-tool precedence: a non-empty `over` wins, else the non-empty `seed`.
fn prefer_non_empty<T>(
    over: Option<T>,
    seed: Option<T>,
    is_empty: impl Fn(&T) -> bool,
) -> Option<T> {
    over.filter(|o| !is_empty(o))
        .or_else(|| seed.filter(|s| !is_empty(s)))
}

/// Acquire the turn-sampling permit for this session, or `None` when the gate is `None` (ungated).
/// A subagent's excess turns queue on `acquire_owned`; the permit releases on drop.
/// The semaphore is never closed, so `.ok()` fails open to ungated for this turn.
async fn acquire_subagent_sampling_permit(
    gate: &Option<Arc<tokio::sync::Semaphore>>,
) -> Option<tokio::sync::OwnedSemaphorePermit> {
    let semaphore = gate.as_ref()?;
    semaphore.clone().acquire_owned().await.ok()
}

/// The cutoff a subagent inherits: a non-empty per-turn `base` wins per tool, else the `seed`.
fn resolve_configured_cutoff(
    seed: Option<xai_grok_sampling_types::ToolOverrides>,
    base: Option<&xai_grok_sampling_types::ToolOverrides>,
) -> xai_grok_sampling_types::ToolOverrides {
    use xai_grok_sampling_types::{ToolOverrides, WebSearchOptions, XSearchOptions};
    let ToolOverrides {
        x_search: seed_x,
        web_search: seed_w,
    } = seed.unwrap_or_default();
    let (over_x, over_w) =
        base.map_or((None, None), |b| (b.x_search.clone(), b.web_search.clone()));
    ToolOverrides {
        x_search: prefer_non_empty(over_x, seed_x, XSearchOptions::is_empty),
        web_search: prefer_non_empty(over_w, seed_w, WebSearchOptions::is_empty),
    }
}

#[cfg(test)]
#[path = "sampler_turn_tests.rs"]
mod tests;

#[cfg(test)]
mod stream_drain_tests {
    use super::{StreamDrainOutcome, error_after_stream_drain, stream_drain_outcome};

    #[tokio::test(start_paused = true)]
    async fn acknowledged_barrier_is_distinct_from_revocation() {
        let (tx, rx) = tokio::sync::oneshot::channel();
        tx.send(()).expect("receiver stays live");
        assert_eq!(
            stream_drain_outcome(rx).await,
            StreamDrainOutcome::Acknowledged
        );

        let (tx, rx) = tokio::sync::oneshot::channel();
        drop(tx);
        assert_eq!(stream_drain_outcome(rx).await, StreamDrainOutcome::Revoked);
    }

    #[tokio::test(start_paused = true)]
    async fn live_stalled_barrier_times_out() {
        let (_tx, rx) = tokio::sync::oneshot::channel();
        assert_eq!(stream_drain_outcome(rx).await, StreamDrainOutcome::TimedOut);
    }

    #[test]
    fn failed_drain_revocation_supersedes_original_error() {
        let original = xai_grok_sampler::SamplingErrorInfo {
            kind: xai_grok_sampler::SamplingErrorKind::RateLimited,
            status_code: Some(429),
            message: "original sampling failure".to_string(),
            is_retryable: true,
            retry_after_secs: Some(1),
            should_retry: None,
            error_code: None,
            model_metadata: None,
            empty_response_context: None,
            doom_loop_triggers: None,
            doom_loop_aborted_at_chunk: None,
            credential: xai_grok_sampling_types::SentCredential::Unknown,
        };
        let result = error_after_stream_drain(StreamDrainOutcome::Revoked, original);
        assert_eq!(
            result.message,
            "sampling result revoked by turn cancellation or rewind"
        );
        assert!(!result.is_retryable);
    }
}
