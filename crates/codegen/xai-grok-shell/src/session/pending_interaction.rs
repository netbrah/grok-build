//! Permissions, `ask_user_question`, and plan approval are **blocking ACP reverse-requests**.
//! The agent parks a tool-loop future on an in-memory oneshot and waits for the driver to answer.
//! While such a request is open we record it here, keyed by `tool_call_id` (stable, lives in the transcript, so it survives reconnect).
//! This registry is the single source of truth for "what is pending right now".
//! The roster reads it to report [`crate::agent::roster::RosterActivity::NeedsInput`].
//!
//! Pending interactions are **requests, not notifications**: they are never persisted.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use agent_client_protocol as acp;
use xai_acp_lib::AcpAgentGatewaySender as GatewaySender;

use crate::extensions::notification::{SessionNotification, SessionUpdate as XaiSessionUpdate};
use crate::session::persistence::{PersistenceMsg, store_actor::StepStoreOp};
use crate::session::script_replay_host::{
    ParkedHumanInteraction, ScriptReplayHost, SessionScriptReplayHost, StepIntentRequest,
};
use crate::session::storage::journal_v2::DEFAULT_MAX_CRASH_RESTARTS;
use xai_grok_session_kernel::frame::{
    FrameClass, JournalEntryKind, PendingKind as KernelPendingKind, SignalKey, StepEffect, StepId,
    StepOutcome, WakeReason,
};

/// Shared per-session map of open reverse-requests, keyed by `tool_call_id`.
/// Mirrors the `current_prompt_id` signal on [`crate::session::handle::SessionHandle`].
/// The same `Arc` is shared between the session actor (which mutates it) and the handle (which the roster reads synchronously).
pub type PendingInteractions = Arc<Mutex<HashMap<String, PendingKind>>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PendingKind {
    /// `request_permission` for a tool action.
    Permission,
    /// `x.ai/ask_user_question`.
    Question,
    /// `x.ai/exit_plan_mode` plan approval.
    PlanApproval,
    McpElicitation,
}

impl PendingKind {
    pub(crate) const fn as_key_segment(self) -> &'static str {
        match self {
            Self::Permission => "permission",
            Self::Question => "question",
            Self::PlanApproval => "plan_approval",
            Self::McpElicitation => "mcp_elicitation",
        }
    }

    pub(crate) const fn to_kernel(self) -> KernelPendingKind {
        match self {
            Self::Permission => KernelPendingKind::Permission,
            Self::Question => KernelPendingKind::Question,
            Self::PlanApproval => KernelPendingKind::PlanApproval,
            Self::McpElicitation => KernelPendingKind::McpElicitation,
        }
    }

    pub(crate) const fn from_kernel(kind: KernelPendingKind) -> Self {
        match kind {
            KernelPendingKind::Permission => Self::Permission,
            KernelPendingKind::Question => Self::Question,
            KernelPendingKind::PlanApproval => Self::PlanApproval,
            KernelPendingKind::McpElicitation => Self::McpElicitation,
        }
    }
}

/// Deterministic parent-scoped key for a child session's pending reverse-request, incorporating
/// `(child_session_id, call_instance, pending_kind)` so sibling reuse of raw tool-call IDs,
/// repeated calls on the same raw ID, and distinct dialog kinds never collide in the parent.
pub(crate) fn correlate_child_interaction_key(
    child_session_id: &str,
    call_instance: &str,
    kind: PendingKind,
) -> String {
    format!(
        "subagent:{child_session_id}:{}:{call_instance}",
        kind.as_key_segment()
    )
}

/// Routing target for pending reverse-request dialogs (`Permission`, `Question`, `PlanApproval`,
/// `McpElicitation`).
///
/// - Root sessions register on their own `pending` map and `session_id` using the raw `tool_call_id`.
/// - Subagent children register on their **parent** session's `pending` map and `session_id` using
///   a correlated key incorporating `(child_session_id, call_instance, pending_kind)` so
///   `PendingInteractionGuard`, `AcpPrompter`, and non-permission `ExtRequest` dialogs all agree
///   on ONE parent session and ONE collision-free key.
#[derive(Clone)]
pub(crate) struct PendingInteractionTarget {
    pending: PendingInteractions,
    session_id: acp::SessionId,
    child_session_id: Option<String>,
    call_instance_seq: Arc<std::sync::atomic::AtomicU64>,
    replay_host: Option<SessionScriptReplayHost>,
    parent_mirror: Option<SessionScriptReplayHost>,
}

impl PendingInteractionTarget {
    pub(crate) fn root(pending: PendingInteractions, session_id: acp::SessionId) -> Self {
        Self {
            pending,
            session_id,
            child_session_id: None,
            call_instance_seq: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            replay_host: None,
            parent_mirror: None,
        }
    }

    pub(crate) fn for_child(
        parent_pending: PendingInteractions,
        parent_session_id: acp::SessionId,
        child_session_id: String,
    ) -> Self {
        Self::for_child_with_seq(
            parent_pending,
            parent_session_id,
            child_session_id,
            Arc::new(std::sync::atomic::AtomicU64::new(0)),
        )
    }

    pub(crate) fn for_child_with_seq(
        parent_pending: PendingInteractions,
        parent_session_id: acp::SessionId,
        child_session_id: String,
        call_instance_seq: Arc<std::sync::atomic::AtomicU64>,
    ) -> Self {
        Self {
            pending: parent_pending,
            session_id: parent_session_id,
            child_session_id: Some(child_session_id),
            call_instance_seq,
            replay_host: None,
            parent_mirror: None,
        }
    }

    pub(crate) fn with_optional_replay_host(
        mut self,
        replay_host: Option<SessionScriptReplayHost>,
    ) -> Self {
        self.replay_host = replay_host;
        self
    }

    pub(crate) fn with_optional_parent_mirror(
        mut self,
        parent_mirror: Option<SessionScriptReplayHost>,
    ) -> Self {
        self.parent_mirror = parent_mirror;
        self
    }

    pub(crate) fn routing_session_id(&self) -> &acp::SessionId {
        &self.session_id
    }

    pub(crate) fn pending_registry(&self) -> PendingInteractions {
        self.pending.clone()
    }

    /// Mint the `(routing_session_id, interaction_key)` pair for one dialog instance before
    /// constructing the wire request, then call [`PendingInteractionReservation::arm`] right
    /// before awaiting the reverse-request.
    pub(crate) fn prepare(
        &self,
        raw_tool_call_id: &str,
        kind: PendingKind,
    ) -> PendingInteractionReservation {
        let key = match &self.child_session_id {
            Some(child_id) => {
                let seq = self
                    .call_instance_seq
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                    .wrapping_add(1);
                let call_instance = format!("{raw_tool_call_id}#{seq}");
                correlate_child_interaction_key(child_id, &call_instance, kind)
            }
            None => raw_tool_call_id.to_owned(),
        };
        PendingInteractionReservation {
            pending: self.pending.clone(),
            session_id: self.session_id.clone(),
            child_session_id: self.child_session_id.clone(),
            key,
            kind,
            replay_host: self.replay_host.clone(),
            parent_mirror: self.parent_mirror.clone(),
        }
    }
}

/// Prepared `(parent_session_id, correlated_key)` for a single pending dialog instance.
pub(crate) struct PendingInteractionReservation {
    pending: PendingInteractions,
    session_id: acp::SessionId,
    child_session_id: Option<String>,
    key: String,
    kind: PendingKind,
    replay_host: Option<SessionScriptReplayHost>,
    parent_mirror: Option<SessionScriptReplayHost>,
}

struct DurableParkHandle {
    interaction_id: String,
    own: Option<(SessionScriptReplayHost, StepId)>,
    parent: Option<(SessionScriptReplayHost, StepId)>,
}

impl PendingInteractionReservation {
    pub(crate) fn session_id(&self) -> &acp::SessionId {
        &self.session_id
    }

    pub(crate) fn key(&self) -> &str {
        &self.key
    }

    pub(crate) fn arm(self, gateway: GatewaySender) -> PendingInteractionGuard {
        PendingInteractionGuard::new_with_park(
            self.pending,
            gateway,
            self.session_id,
            self.key,
            self.kind,
            None,
        )
    }

    /// Durably store `prompt_payload_json` in CAS and commit `StepParked(HumanInteraction)`
    /// (plus a parent-correlated mirrored `StepParked` on `SubagentInvocation` when running
    /// inside a subagent) BEFORE arming the live in-memory reverse-request guard.
    pub(crate) async fn park_and_arm(
        self,
        gateway: GatewaySender,
        call_id: &str,
        hook_name: Option<String>,
        prompt_payload_json: &[u8],
    ) -> PendingInteractionGuard {
        let kernel_kind = self.kind.to_kernel();
        let unique_suffix = uuid::Uuid::now_v7().simple();
        // R18: Arm cleanup drop guards BEFORE awaiting intend_and_start / park so
        // cancelling this future while the store actor has queued the park still
        // cancels and settles the step on drop.
        let mut own = CancelParkedOnDrop(None);
        if let Some(host) = self.replay_host {
            let step_id = StepId::new(format!(
                "interaction:{}:{}:{}",
                self.kind.as_key_segment(),
                self.key,
                unique_suffix
            ));
            own.0 = Some((host.clone(), step_id.clone()));
            let intended = host
                .intend_and_start(StepIntentRequest {
                    step_id: step_id.clone(),
                    turn_id: 1,
                    parent_step_id: None,
                    detached: false,
                    effect: StepEffect::HostTool {
                        call_id: call_id.to_owned(),
                        tool_name: self.kind.as_key_segment().to_owned(),
                    },
                    tool_allows_safe: false,
                    caller_requests_safe: false,
                    budget_lease: None,
                    args_bytes: b"{}".to_vec(),
                })
                .await;
            let parked = intended.is_ok()
                && host
                    .park_human_interaction(
                        step_id.clone(),
                        kernel_kind,
                        self.key.clone(),
                        call_id.to_owned(),
                        hook_name.clone(),
                        prompt_payload_json,
                    )
                    .await
                    .is_ok();
            if !parked {
                if intended.is_ok() {
                    let _ = host
                        .request_cancel(step_id.clone(), "park_human_interaction failed")
                        .await;
                    let _ = host.settle_or_drain(step_id, StepOutcome::Cancelled).await;
                }
                own.0 = None;
            }
        }

        let mut parent_guard = CancelParkedOnDrop(None);
        if let (Some(parent_host), Some(child_id)) = (self.parent_mirror, self.child_session_id) {
            let parent_step_id = StepId::new(format!(
                "subagent-interaction:{}:{}",
                self.key, unique_suffix
            ));
            parent_guard.0 = Some((parent_host.clone(), parent_step_id.clone()));
            let intended = parent_host
                .intend_and_start(StepIntentRequest {
                    step_id: parent_step_id.clone(),
                    turn_id: 1,
                    parent_step_id: None,
                    detached: false,
                    effect: StepEffect::SubagentInvocation {
                        child_session_id: child_id,
                        detached: false,
                    },
                    tool_allows_safe: false,
                    caller_requests_safe: false,
                    budget_lease: None,
                    args_bytes: b"{}".to_vec(),
                })
                .await;
            let parked = intended.is_ok()
                && parent_host
                    .park_human_interaction(
                        parent_step_id.clone(),
                        kernel_kind,
                        self.key.clone(),
                        call_id.to_owned(),
                        hook_name,
                        prompt_payload_json,
                    )
                    .await
                    .is_ok();
            if !parked {
                if intended.is_ok() {
                    let _ = parent_host
                        .request_cancel(
                            parent_step_id.clone(),
                            "parent mirror park_human_interaction failed",
                        )
                        .await;
                    let _ = parent_host
                        .settle_or_drain(parent_step_id, StepOutcome::Cancelled)
                        .await;
                }
                parent_guard.0 = None;
            }
        }

        let own = own.0.take();
        let parent = parent_guard.0.take();
        let park_handle = (own.is_some() || parent.is_some()).then(|| DurableParkHandle {
            interaction_id: self.key.clone(),
            own,
            parent,
        });

        PendingInteractionGuard::new_with_park(
            self.pending,
            gateway,
            self.session_id,
            self.key,
            self.kind,
            park_handle,
        )
    }
}

/// Unified Layer 4A reconnect re-emitter covering ALL 4 `PendingKind`s (`Permission`,
/// `Question`, `PlanApproval`, `McpElicitation`) including parent-correlated child dialogs.
/// Reads every `StepPhase::Parked` human interaction directly from `StepFoldState` + CAS.
pub(crate) async fn reemit_parked_interactions(
    host: &SessionScriptReplayHost,
    pending: &PendingInteractions,
    session_id: &acp::SessionId,
    gateway: &GatewaySender,
) -> std::io::Result<Vec<ParkedHumanInteraction>> {
    reemit_parked_interactions_filtered(host, pending, session_id, gateway, true)
        .await
        .map(|items| items.into_iter().map(|(item, _)| item).collect())
}

/// Same as [`reemit_parked_interactions`], returning `(item, inserted)` and allowing callers to
/// skip `PendingKind::PlanApproval` entries when a plan-approval dialog is already live or
/// in-flight (avoiding phantom `PendingInteraction`/`InteractionResolved` blips).
pub(crate) async fn reemit_parked_interactions_filtered(
    host: &SessionScriptReplayHost,
    pending: &PendingInteractions,
    session_id: &acp::SessionId,
    gateway: &GatewaySender,
    include_plan_approval: bool,
) -> std::io::Result<Vec<(ParkedHumanInteraction, bool)>> {
    let parked = host
        .parked_human_interactions()
        .await
        .map_err(std::io::Error::other)?;
    let mut out = Vec::with_capacity(parked.len());
    for item in parked {
        let kind = PendingKind::from_kernel(item.kind);
        if !include_plan_approval && kind == PendingKind::PlanApproval {
            continue;
        }
        let inserted = {
            let mut map = pending.lock().unwrap_or_else(|e| e.into_inner());
            map.insert(item.interaction_id.clone(), kind).is_none()
        };
        if inserted {
            broadcast(
                gateway,
                session_id,
                XaiSessionUpdate::PendingInteraction {
                    tool_call_id: item.interaction_id.clone(),
                    kind,
                },
            );
        }
        out.push((item, inserted));
    }
    Ok(out)
}

/// Settle-cancel an orphaned parked human interaction whose original live handler was lost
/// across crash/restart, without inserting it into `pending_interactions` (F-07 / R07).
pub(crate) async fn cancel_orphaned_parked_interaction(
    host: &SessionScriptReplayHost,
    item: &ParkedHumanInteraction,
    reason: impl Into<String>,
) -> Result<(), crate::session::script_replay_host::ScriptHostError> {
    host.request_cancel(item.step_id.clone(), reason.into())
        .await?;
    host.settle_or_drain(item.step_id.clone(), StepOutcome::Cancelled)
        .await
}

/// Single-flight RAII guard serializing `SessionActor::resume_plan_approval` per live
/// `PendingInteractions` registry across async CAS/filesystem I/O.
/// Holds an `Arc` clone of `pending` so its pointer identity remains uniquely reserved until drop.
pub(crate) struct PlanApprovalResumeGuard {
    _pending: PendingInteractions,
    key: usize,
}

fn active_plan_approval_resumes() -> &'static Mutex<std::collections::HashSet<usize>> {
    static ACTIVE: std::sync::OnceLock<Mutex<std::collections::HashSet<usize>>> =
        std::sync::OnceLock::new();
    ACTIVE.get_or_init(|| Mutex::new(std::collections::HashSet::new()))
}

impl PlanApprovalResumeGuard {
    pub(crate) fn try_acquire(pending: &PendingInteractions) -> Option<Self> {
        let key = Arc::as_ptr(pending) as usize;
        let mut active = active_plan_approval_resumes()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if active.insert(key) {
            Some(Self {
                _pending: pending.clone(),
                key,
            })
        } else {
            None
        }
    }
}

impl Drop for PlanApprovalResumeGuard {
    fn drop(&mut self) {
        let mut active = active_plan_approval_resumes()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        active.remove(&self.key);
    }
}

/// RAII cleanup guard for interaction IDs inserted into `pending` during reconnect re-drive.
/// Removes any still-present keys and broadcasts `InteractionResolved` on drop.
pub(crate) struct PendingInteractionKeysGuard {
    pending: PendingInteractions,
    gateway: GatewaySender,
    session_id: acp::SessionId,
    tool_call_ids: Vec<String>,
}

impl PendingInteractionKeysGuard {
    pub(crate) fn new(
        pending: PendingInteractions,
        gateway: GatewaySender,
        session_id: acp::SessionId,
        tool_call_ids: Vec<String>,
    ) -> Self {
        Self {
            pending,
            gateway,
            session_id,
            tool_call_ids,
        }
    }
}

impl Drop for PendingInteractionKeysGuard {
    fn drop(&mut self) {
        let removed_ids: Vec<String> = {
            let mut map = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            self.tool_call_ids
                .iter()
                .filter(|id| map.remove(id.as_str()).is_some())
                .cloned()
                .collect()
        };
        for tool_call_id in removed_ids {
            broadcast(
                &self.gateway,
                &self.session_id,
                XaiSessionUpdate::InteractionResolved { tool_call_id },
            );
        }
    }
}

/// Settle a previously parked Layer 4A human interaction rehydrated on reconnect and remove its
/// entry from the live `pending` registry (broadcasting `InteractionResolved` if present).
pub(crate) async fn settle_parked_interaction(
    host: &SessionScriptReplayHost,
    pending: &PendingInteractions,
    gateway: &GatewaySender,
    session_id: &acp::SessionId,
    item: &ParkedHumanInteraction,
    delivery_id: impl Into<String>,
    payload_bytes: Option<&[u8]>,
) {
    let signal_key = SignalKey::new(item.interaction_id.clone());
    let wake = WakeReason::HumanResponse {
        interaction_id: item.interaction_id.clone(),
    };
    let _ = host
        .deliver_signal(
            item.step_id.clone(),
            signal_key,
            delivery_id.into(),
            payload_bytes,
        )
        .await;
    let _ = host.resume_step(item.step_id.clone(), wake).await;
    let outcome = match payload_bytes {
        Some(bytes) => host
            .succeeded_outcome(bytes)
            .await
            .unwrap_or(StepOutcome::Succeeded { result: None }),
        None => StepOutcome::Succeeded { result: None },
    };
    let _ = host.settle_or_drain(item.step_id.clone(), outcome).await;
    let removed = {
        let mut map = pending.lock().unwrap_or_else(|e| e.into_inner());
        map.remove(&item.interaction_id).is_some()
    };
    if removed {
        broadcast(
            gateway,
            session_id,
            XaiSessionUpdate::InteractionResolved {
                tool_call_id: item.interaction_id.clone(),
            },
        );
    }
}

pub(crate) fn has_parked_plan_approval(pending: &PendingInteractions) -> bool {
    pending
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .values()
        .any(|k| *k == PendingKind::PlanApproval)
}

/// Fire-and-forget broadcast of a session notification carrying a `sessionId` (so the routing layer fans it out to every subscriber).
/// Never persisted.
fn broadcast(gateway: &GatewaySender, session_id: &acp::SessionId, update: XaiSessionUpdate) {
    let notification = SessionNotification {
        session_id: session_id.clone(),
        update,
        meta: None,
    };
    if let Ok(params) = serde_json::value::to_raw_value(&notification) {
        gateway.forward_fire_and_forget(acp::ExtNotification::new(
            "x.ai/session_notification",
            params.into(),
        ));
    }
}

/// RAII guard registering an open reverse-request for the lifetime of the parked oneshot.
///
/// Drop runs whether the await returns normally, is cancelled, or errors.
pub(crate) struct PendingInteractionGuard {
    pending: PendingInteractions,
    gateway: GatewaySender,
    session_id: acp::SessionId,
    tool_call_id: String,
    durable_park: Option<DurableParkHandle>,
}

impl PendingInteractionGuard {
    /// Register a pending interaction and broadcast `pending_interaction`.
    pub(crate) fn new(
        pending: PendingInteractions,
        gateway: GatewaySender,
        session_id: acp::SessionId,
        tool_call_id: String,
        kind: PendingKind,
    ) -> Self {
        Self::new_with_park(pending, gateway, session_id, tool_call_id, kind, None)
    }

    fn new_with_park(
        pending: PendingInteractions,
        gateway: GatewaySender,
        session_id: acp::SessionId,
        tool_call_id: String,
        kind: PendingKind,
        durable_park: Option<DurableParkHandle>,
    ) -> Self {
        {
            let mut map = pending.lock().unwrap_or_else(|e| e.into_inner());
            map.insert(tool_call_id.clone(), kind);
        }
        broadcast(
            &gateway,
            &session_id,
            XaiSessionUpdate::PendingInteraction {
                tool_call_id: tool_call_id.clone(),
                kind,
            },
        );
        Self {
            pending,
            gateway,
            session_id,
            tool_call_id,
            durable_park,
        }
    }

    /// Commit `SignalDelivered` (OutOfBand) + `StepResumed(HumanResponse)` + `StepSettled`
    /// on both the own journal and any parent-correlated subagent mirror when a response arrives.
    /// F-24/R18: Disarms `own` and `parent` individually ONLY after each target's settlement
    /// succeeds so aborting mid-await still cleans up remaining targets on drop.
    pub(crate) async fn resolve(
        mut self,
        delivery_id: impl Into<String>,
        payload_bytes: Option<&[u8]>,
    ) {
        let delivery_id = delivery_id.into();
        let own_target = self
            .durable_park
            .as_ref()
            .and_then(|h| h.own.clone());
        let parent_target = self
            .durable_park
            .as_ref()
            .and_then(|h| h.parent.clone());
        let interaction_id = self
            .durable_park
            .as_ref()
            .map(|h| h.interaction_id.clone());
        if let Some(interaction_id) = interaction_id {
            let signal_key = SignalKey::new(interaction_id.clone());
            let wake = WakeReason::HumanResponse { interaction_id };
            if let Some((host, step_id)) = own_target {
                let delivered = host
                    .deliver_signal(
                        step_id.clone(),
                        signal_key.clone(),
                        delivery_id.clone(),
                        payload_bytes,
                    )
                    .await;
                let resumed = delivered.is_ok()
                    && host.resume_step(step_id.clone(), wake.clone()).await.is_ok();
                if resumed {
                    let outcome = match payload_bytes {
                        Some(bytes) => host
                            .succeeded_outcome(bytes)
                            .await
                            .unwrap_or(StepOutcome::Succeeded { result: None }),
                        None => StepOutcome::Succeeded { result: None },
                    };
                    if host.settle_or_drain(step_id, outcome).await.is_ok()
                        && let Some(h) = self.durable_park.as_mut()
                    {
                        h.own = None;
                    }
                }
            }
            if let Some((host, step_id)) = parent_target {
                let delivered = host
                    .deliver_signal(
                        step_id.clone(),
                        signal_key,
                        delivery_id,
                        payload_bytes,
                    )
                    .await;
                let resumed = delivered.is_ok()
                    && host.resume_step(step_id.clone(), wake).await.is_ok();
                if resumed {
                    let outcome = match payload_bytes {
                        Some(bytes) => host
                            .succeeded_outcome(bytes)
                            .await
                            .unwrap_or(StepOutcome::Succeeded { result: None }),
                        None => StepOutcome::Succeeded { result: None },
                    };
                    if host.settle_or_drain(step_id, outcome).await.is_ok()
                        && let Some(h) = self.durable_park.as_mut()
                    {
                        h.parent = None;
                    }
                }
            }
            if self
                .durable_park
                .as_ref()
                .is_some_and(|h| h.own.is_none() && h.parent.is_none())
            {
                self.durable_park = None;
            }
        }
        drop(self);
    }

    /// Commit `StepCancelRequested` (OutOfBand) + `StepSettled(Cancelled)` on intentional
    /// cancellation (for example server-cancelled MCP elicitation or timed-out
    /// `ask_user_question`) so future reconnects do not re-emit orphaned parked dialogs.
    /// F-24/R18: Disarms each target individually ONLY after its settlement succeeds.
    pub(crate) async fn cancel(mut self, reason: impl Into<String>) {
        let reason = reason.into();
        let own_target = self
            .durable_park
            .as_ref()
            .and_then(|h| h.own.clone());
        let parent_target = self
            .durable_park
            .as_ref()
            .and_then(|h| h.parent.clone());
        if let Some((host, step_id)) = own_target {
            let _ = host.request_cancel(step_id.clone(), reason.clone()).await;
            if host
                .settle_or_drain(step_id, StepOutcome::Cancelled)
                .await
                .is_ok()
                && let Some(h) = self.durable_park.as_mut()
            {
                h.own = None;
            }
        }
        if let Some((host, step_id)) = parent_target {
            let _ = host.request_cancel(step_id.clone(), reason).await;
            if host
                .settle_or_drain(step_id, StepOutcome::Cancelled)
                .await
                .is_ok()
                && let Some(h) = self.durable_park.as_mut()
            {
                h.parent = None;
            }
        }
        if self
            .durable_park
            .as_ref()
            .is_some_and(|h| h.own.is_none() && h.parent.is_none())
        {
            self.durable_park = None;
        }
        drop(self);
    }

    /// Disarm durable cancel-on-drop while still cleaning up the in-memory pending entry.
    /// Used ONLY on client-disconnect transport errors where the parked approval must stay open
    /// in CAS for future reconnect re-emission.
    pub(crate) fn disarm_durable_park(mut self) {
        self.durable_park = None;
        drop(self);
    }
}

fn enqueue_cancel_and_settle_on_drop(host: &SessionScriptReplayHost, step_id: StepId) {
    let (cancel_reply, _cancel_rx) = tokio::sync::oneshot::channel();
    let _ = host
        .persistence_tx()
        .send(PersistenceMsg::StepStore(Box::new(
            StepStoreOp::AppendFrame {
                class: FrameClass::OutOfBand,
                entry: Box::new(JournalEntryKind::StepCancelRequested {
                    step_id: step_id.clone(),
                    reason: "pending interaction dropped before resolution".to_owned(),
                }),
                max_crash_restarts: DEFAULT_MAX_CRASH_RESTARTS,
                reply: cancel_reply,
            },
        )));
    let (settle_reply, _settle_rx) = tokio::sync::oneshot::channel();
    let _ = host
        .persistence_tx()
        .send(PersistenceMsg::StepStore(Box::new(
            StepStoreOp::AppendFrame {
                class: FrameClass::InBand,
                entry: Box::new(JournalEntryKind::StepSettled {
                    step_id,
                    outcome: StepOutcome::Cancelled,
                }),
                max_crash_restarts: DEFAULT_MAX_CRASH_RESTARTS,
                reply: settle_reply,
            },
        )));
}

struct CancelParkedOnDrop(Option<(SessionScriptReplayHost, StepId)>);

impl Drop for CancelParkedOnDrop {
    fn drop(&mut self) {
        if let Some((host, step_id)) = self.0.take() {
            enqueue_cancel_and_settle_on_drop(&host, step_id);
        }
    }
}

impl Drop for PendingInteractionGuard {
    fn drop(&mut self) {
        // When a turn future is aborted mid-await without explicit `resolve`, `cancel`, or
        // `disarm_durable_park`, synchronously enqueue `StepCancelRequested` + `StepSettled(Cancelled)`
        // onto the FIFO single-writer `SessionStoreActor` channel so cancelled interactions never
        // survive as ghost parked dialogs across reconnects.
        if let Some(handle) = self.durable_park.take() {
            for (host, step_id) in [handle.own, handle.parent].into_iter().flatten() {
                enqueue_cancel_and_settle_on_drop(&host, step_id);
            }
        }
        let removed = {
            let mut map = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            map.remove(&self.tool_call_id).is_some()
        };
        // First-answer-wins: only announce resolution if this guard actually owned the live entry
        if removed {
            broadcast(
                &self.gateway,
                &self.session_id,
                XaiSessionUpdate::InteractionResolved {
                    tool_call_id: self.tool_call_id.clone(),
                },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new_registry() -> PendingInteractions {
        Arc::new(Mutex::new(HashMap::new()))
    }

    #[test]
    fn guard_inserts_then_removes() {
        let reg = new_registry();
        // No gateway round-trip is exercised here (broadcast is best-effort and a dead sender drops)
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let gateway = GatewaySender::new(tx);
        {
            let _g = PendingInteractionGuard::new(
                reg.clone(),
                gateway,
                acp::SessionId::new("sess-1"),
                "call-1".to_string(),
                PendingKind::Permission,
            );
            assert_eq!(reg.lock().unwrap().len(), 1);
            assert_eq!(
                reg.lock().unwrap().get("call-1").copied(),
                Some(PendingKind::Permission)
            );
        }
        assert!(reg.lock().unwrap().is_empty());
    }

    #[test]
    fn has_parked_plan_approval_only_counts_plan_approval() {
        let reg = new_registry();
        assert!(!has_parked_plan_approval(&reg));

        reg.lock()
            .unwrap()
            .insert("perm".to_string(), PendingKind::Permission);
        reg.lock()
            .unwrap()
            .insert("q".to_string(), PendingKind::Question);
        assert!(
            !has_parked_plan_approval(&reg),
            "permission/question parks must not count as a parked approval"
        );

        reg.lock()
            .unwrap()
            .insert("plan".to_string(), PendingKind::PlanApproval);
        assert!(has_parked_plan_approval(&reg));

        reg.lock().unwrap().remove("plan");
        assert!(!has_parked_plan_approval(&reg));
    }

    #[test]
    fn has_parked_plan_approval_recovers_poisoned_lock() {
        let reg = new_registry();
        reg.lock()
            .unwrap()
            .insert("plan".to_string(), PendingKind::PlanApproval);

        let reg_poison = reg.clone();
        let _ = std::thread::spawn(move || {
            let _g = reg_poison.lock().unwrap();
            panic!("poison pending_interactions");
        })
        .join();
        assert!(
            reg.lock().is_err(),
            "precondition: the lock must be poisoned"
        );

        assert!(
            has_parked_plan_approval(&reg),
            "a poisoned lock must still surface the parked approval, not panic"
        );
    }

    #[test]
    fn child_target_routes_to_parent_and_isolates_sibling_id_reuse_and_cancellation() {
        let parent_reg = new_registry();
        let parent_sid = acp::SessionId::new("parent-root");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let gateway = GatewaySender::new(tx);

        let sibling_a = PendingInteractionTarget::for_child(
            parent_reg.clone(),
            parent_sid.clone(),
            "child-a".to_owned(),
        );
        let sibling_b = PendingInteractionTarget::for_child(
            parent_reg.clone(),
            parent_sid.clone(),
            "child-b".to_owned(),
        );

        // Both siblings emit the exact same raw tool_call_id ("call_1").
        let res_a = sibling_a.prepare("call_1", PendingKind::Permission);
        let res_b = sibling_b.prepare("call_1", PendingKind::Permission);
        let key_a = res_a.key().to_owned();
        let key_b = res_b.key().to_owned();
        assert_eq!(res_a.session_id(), &parent_sid);
        assert_eq!(res_b.session_id(), &parent_sid);
        assert_ne!(key_a, key_b, "sibling keys must not collide");
        assert!(key_a.contains("child-a") && key_a.contains("permission"));
        assert!(key_b.contains("child-b") && key_b.contains("permission"));

        let guard_a = res_a.arm(gateway.clone());
        let guard_b = res_b.arm(gateway.clone());
        {
            let map = parent_reg.lock().unwrap();
            assert_eq!(map.len(), 2);
            assert_eq!(map.get(&key_a).copied(), Some(PendingKind::Permission));
            assert_eq!(map.get(&key_b).copied(), Some(PendingKind::Permission));
        }

        // Cancel sibling A only: its entry drops while sibling B stays registered on parent.
        drop(guard_a);
        {
            let map = parent_reg.lock().unwrap();
            assert_eq!(map.len(), 1);
            assert!(!map.contains_key(&key_a));
            assert_eq!(map.get(&key_b).copied(), Some(PendingKind::Permission));
        }

        drop(guard_b);
        assert!(parent_reg.lock().unwrap().is_empty());

        // Every broadcast notification must target parent_sid (never child_a / child_b).
        let mut updates = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            if let xai_acp_lib::AcpClientMessage::ExtNotification(notif) = msg {
                let parsed: SessionNotification =
                    serde_json::from_str(notif.params.get()).unwrap();
                assert_eq!(parsed.session_id, parent_sid);
                updates.push(parsed.update);
            }
        }
        assert_eq!(updates.len(), 4);
        assert!(matches!(
            &updates[2],
            XaiSessionUpdate::InteractionResolved { tool_call_id } if tool_call_id == &key_a
        ));
        assert!(matches!(
            &updates[3],
            XaiSessionUpdate::InteractionResolved { tool_call_id } if tool_call_id == &key_b
        ));
    }

    #[test]
    fn same_child_repeated_raw_id_and_distinct_kinds_produce_unique_parent_keys() {
        let parent_reg = new_registry();
        let parent_sid = acp::SessionId::new("parent-root");
        let child = PendingInteractionTarget::for_child(
            parent_reg,
            parent_sid,
            "child-1".to_owned(),
        );
        let perm_1 = child.prepare("call_1", PendingKind::Permission);
        let perm_2 = child.prepare("call_1", PendingKind::Permission);
        let q_1 = child.prepare("call_1", PendingKind::Question);
        let plan_1 = child.prepare("call_1", PendingKind::PlanApproval);
        let elicit_1 = child.prepare("call_1", PendingKind::McpElicitation);

        let keys: std::collections::HashSet<&str> = [
            perm_1.key(),
            perm_2.key(),
            q_1.key(),
            plan_1.key(),
            elicit_1.key(),
        ]
        .into_iter()
        .collect();
        assert_eq!(
            keys.len(),
            5,
            "repeated call instances and distinct dialog kinds must all get distinct parent keys"
        );
    }

    #[test]
    fn concurrent_sibling_mixed_dialog_cancellation_preserves_surviving_siblings() {
        let parent_reg = new_registry();
        let parent_sid = acp::SessionId::new("parent-root");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let gw = GatewaySender::new(tx);

        let child_a = PendingInteractionTarget::for_child(
            parent_reg.clone(),
            parent_sid.clone(),
            "child-a".into(),
        );
        let child_b = PendingInteractionTarget::for_child(
            parent_reg.clone(),
            parent_sid.clone(),
            "child-b".into(),
        );

        let res_a_perm = child_a.prepare("call_1", PendingKind::Permission);
        let res_a_elicit = child_a.prepare("call_1", PendingKind::McpElicitation);
        let res_b_plan = child_b.prepare("call_1", PendingKind::PlanApproval);
        let res_b_perm = child_b.prepare("call_1", PendingKind::Permission);

        let key_a_perm = res_a_perm.key().to_owned();
        let key_a_elicit = res_a_elicit.key().to_owned();
        let key_b_plan = res_b_plan.key().to_owned();
        let key_b_perm = res_b_perm.key().to_owned();

        let guard_a_perm = res_a_perm.arm(gw.clone());
        let guard_a_elicit = res_a_elicit.arm(gw.clone());
        let guard_b_plan = res_b_plan.arm(gw.clone());
        let guard_b_perm = res_b_perm.arm(gw.clone());
        assert_eq!(parent_reg.lock().unwrap().len(), 4);

        // Cancel child A mid-prompt while child B's dialogs remain active.
        drop(guard_a_perm);
        drop(guard_a_elicit);
        {
            let map = parent_reg.lock().unwrap();
            assert_eq!(map.len(), 2);
            assert!(!map.contains_key(&key_a_perm));
            assert!(!map.contains_key(&key_a_elicit));
            assert_eq!(map.get(&key_b_plan), Some(&PendingKind::PlanApproval));
            assert_eq!(map.get(&key_b_perm), Some(&PendingKind::Permission));
        }

        // Now resolve child B cleanly.
        drop(guard_b_plan);
        drop(guard_b_perm);
        assert!(parent_reg.lock().unwrap().is_empty());

        let mut resolved_ids = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            if let xai_acp_lib::AcpClientMessage::ExtNotification(notif) = msg {
                let parsed: SessionNotification = serde_json::from_str(notif.params.get()).unwrap();
                assert_eq!(parsed.session_id, parent_sid);
                if let XaiSessionUpdate::InteractionResolved { tool_call_id } = parsed.update {
                    resolved_ids.push(tool_call_id);
                }
            }
        }
        assert_eq!(
            resolved_ids,
            vec![key_a_perm, key_a_elicit, key_b_plan, key_b_perm]
        );
    }

    #[tokio::test]
    async fn all_five_pending_gates_reemit_from_cas_across_restart_and_clear_on_resolve() {
        use crate::session::persistence::{
            TestGrokHomeGuard,
            store_actor::{self, tests::test_store},
        };
        use crate::session::storage::journal_v2;

        let (home, handle, _chat, dir) = test_store().await;
        let _guard = TestGrokHomeGuard::set(home.path());
        let host = SessionScriptReplayHost::new(handle.tx.clone());
        let reg: PendingInteractions = Arc::new(Mutex::new(HashMap::new()));
        let sid = acp::SessionId::new("root-reconnect");
        let (gw_tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let gw = GatewaySender::new(gw_tx);
        let target = PendingInteractionTarget::root(reg.clone(), sid.clone())
            .with_optional_replay_host(Some(host.clone()));

        // Park all 5 live gate sites (2 Permission sites incl. HookAsk & mcp_file_input,
        // Question, PlanApproval, and McpElicitation).
        let cases: [(&str, PendingKind, Option<&str>, &[u8]); 5] = [
            (
                "perm-tool-hook",
                PendingKind::Permission,
                Some("PreToolUse"),
                br#"{"tool_call_id":"perm-tool-hook","hook_ask":"confirm bash"}"#,
            ),
            (
                "perm-mcp-source",
                PendingKind::Permission,
                None,
                br#"{"tool_call_id":"perm-mcp-source","title":"Read MCP source: /tmp/a.txt"}"#,
            ),
            (
                "question-1",
                PendingKind::Question,
                None,
                br#"{"tool_call_id":"question-1","questions":[{"question":"Ship it?"}]}"#,
            ),
            (
                "plan-1",
                PendingKind::PlanApproval,
                None,
                br#"{"sessionId":"root-reconnect","toolCallId":"plan-1","planContent":"1. Build\n2. Test"}"#,
            ),
            (
                "elicit-1",
                PendingKind::McpElicitation,
                None,
                br#"{"sessionId":"root-reconnect","toolCallId":"elicit-1","serverName":"srv","message":"Enter token"}"#,
            ),
        ];

        let mut guards = Vec::new();
        for (id, kind, hook_name, payload) in cases {
            let res = target.prepare(id, kind);
            let guard = res
                .park_and_arm(gw.clone(), id, hook_name.map(str::to_owned), payload)
                .await;
            guards.push((id, guard));
        }

        // Resolve one (Question) before crash; leave the other 4 parked!
        let q_idx = guards.iter().position(|(id, _)| *id == "question-1").unwrap();
        let (_, q_guard) = guards.remove(q_idx);
        q_guard
            .resolve("delivery-q-1", Some(br#"{"answers":{"0":"yes"}}"#))
            .await;

        // Leak remaining in-memory guards without running Drop (simulating sudden process crash
        // without unwinding or explicit cancel).
        std::mem::forget(guards);

        // Simulate writer handover / restart on disk and verify all 4 surviving parked gates
        // plus their exact CAS prompt_payload_blob bytes survive crash recovery!
        store_actor::retire_writer(&handle.tx);
        drop(handle);
        tokio::task::yield_now().await;

        let recovered_journal = journal_v2::Journal::acquire(&dir).unwrap();
        let fold = recovered_journal.lock().unwrap().step_state();
        let mut recovered_ids: HashMap<String, (KernelPendingKind, Vec<u8>)> = HashMap::new();
        for record in fold.steps.values() {
            if record.phase == xai_grok_session_kernel::step_fold::StepPhase::Parked
                && let Some(xai_grok_session_kernel::frame::ParkReason::HumanInteraction {
                    kind,
                    interaction_id,
                    prompt_payload_blob,
                    ..
                }) = &record.park_reason
            {
                let bytes = journal_v2::read_cas_blob(&dir, prompt_payload_blob).unwrap();
                recovered_ids.insert(interaction_id.clone(), (*kind, bytes));
            }
        }

        assert!(
            !recovered_ids.contains_key("question-1"),
            "resolved interaction must not stay parked"
        );
        assert_eq!(recovered_ids.len(), 4);
        assert_eq!(
            recovered_ids["perm-tool-hook"],
            (
                KernelPendingKind::Permission,
                br#"{"tool_call_id":"perm-tool-hook","hook_ask":"confirm bash"}"#.to_vec()
            )
        );
        assert_eq!(
            recovered_ids["perm-mcp-source"],
            (
                KernelPendingKind::Permission,
                br#"{"tool_call_id":"perm-mcp-source","title":"Read MCP source: /tmp/a.txt"}"#
                    .to_vec()
            )
        );
        assert_eq!(
            recovered_ids["plan-1"],
            (
                KernelPendingKind::PlanApproval,
                br#"{"sessionId":"root-reconnect","toolCallId":"plan-1","planContent":"1. Build\n2. Test"}"#
                    .to_vec()
            )
        );
        assert_eq!(
            recovered_ids["elicit-1"],
            (
                KernelPendingKind::McpElicitation,
                br#"{"sessionId":"root-reconnect","toolCallId":"elicit-1","serverName":"srv","message":"Enter token"}"#
                    .to_vec()
            )
        );
    }

    #[tokio::test]
    async fn child_parking_mirrors_exact_interaction_id_and_cas_blob_onto_parent_for_reconnect() {
        use crate::session::persistence::{
            TestGrokHomeGuard,
            store_actor::tests::test_store,
        };

        let (_parent_home, parent_handle, _parent_chat, _parent_dir) = test_store().await;
        let (_child_home, child_handle, _child_chat, _child_dir) = test_store().await;
        let parent_host = SessionScriptReplayHost::new(parent_handle.tx.clone());
        let child_host = SessionScriptReplayHost::new(child_handle.tx.clone());

        let parent_reg: PendingInteractions = Arc::new(Mutex::new(HashMap::new()));
        let parent_sid = acp::SessionId::new("parent-reconnect");
        let (gw_tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let gw = GatewaySender::new(gw_tx);

        let child_target = PendingInteractionTarget::for_child(
            parent_reg.clone(),
            parent_sid.clone(),
            "child-park-1".into(),
        )
        .with_optional_replay_host(Some(child_host.clone()))
        .with_optional_parent_mirror(Some(parent_host.clone()));

        let payload = br#"{"tool_call_id":"call-child-1","title":"Child bash approval"}"#;
        let reservation = child_target.prepare("call-child-1", PendingKind::Permission);
        let correlated_key = reservation.key().to_owned();
        let _guard = reservation
            .park_and_arm(gw.clone(), "call-child-1", None, payload)
            .await;

        // Verify BOTH child and parent journals have parked HumanInteraction with the EXACT same
        // correlated interaction_id and CAS prompt_payload_blob!
        let child_parked = child_host.parked_human_interactions().await.unwrap();
        let parent_parked = parent_host.parked_human_interactions().await.unwrap();
        assert_eq!(child_parked.len(), 1);
        assert_eq!(parent_parked.len(), 1);
        assert_eq!(child_parked[0].interaction_id, correlated_key);
        assert_eq!(parent_parked[0].interaction_id, correlated_key);
        assert_eq!(
            child_parked[0].prompt_payload_blob,
            parent_parked[0].prompt_payload_blob
        );
        assert_eq!(parent_parked[0].prompt_payload_bytes, payload);

        // Fresh in-memory registry on parent reconnect re-emits the child dialog with zero in-memory state!
        let fresh_reg: PendingInteractions = Arc::new(Mutex::new(HashMap::new()));
        let (reconnect_tx, mut reconnect_rx) = tokio::sync::mpsc::unbounded_channel();
        let reconnect_gw = GatewaySender::new(reconnect_tx);
        let reemitted =
            reemit_parked_interactions(&parent_host, &fresh_reg, &parent_sid, &reconnect_gw)
                .await
                .unwrap();
        assert_eq!(reemitted.len(), 1);
        assert_eq!(reemitted[0].interaction_id, correlated_key);
        assert_eq!(
            fresh_reg.lock().unwrap().get(&correlated_key),
            Some(&PendingKind::Permission)
        );
        let msg = reconnect_rx.try_recv().unwrap();
        match msg {
            xai_acp_lib::AcpClientMessage::ExtNotification(notif) => {
                let parsed: SessionNotification =
                    serde_json::from_str(notif.params.get()).unwrap();
                assert_eq!(parsed.session_id, parent_sid);
                assert!(matches!(
                    parsed.update,
                    XaiSessionUpdate::PendingInteraction { tool_call_id, kind: PendingKind::Permission }
                        if tool_call_id == correlated_key
                ));
            }
            other => panic!("expected ExtNotification, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn settle_parked_interaction_prevents_infinite_reconnect_reemit_and_clears_registry() {
        use crate::session::persistence::store_actor::tests::test_store;

        let (_home, handle, _chat, _dir) = test_store().await;
        let host = SessionScriptReplayHost::new(handle.tx.clone());
        let reg = new_registry();
        let sid = acp::SessionId::new("plan-reconnect-once");
        let (gw_tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let gw = GatewaySender::new(gw_tx);

        let target = PendingInteractionTarget::root(reg.clone(), sid.clone())
            .with_optional_replay_host(Some(host.clone()));
        let guard = target
            .prepare("plan-call-1", PendingKind::PlanApproval)
            .park_and_arm(
                gw.clone(),
                "plan-call-1",
                None,
                br#"{"sessionId":"plan-reconnect-once","toolCallId":"plan-call-1","planContent":"1. Ship"}"#,
            )
            .await;
        // Simulate process disconnect without calling resolve.
        std::mem::forget(guard);

        // First reconnect re-emits the parked plan approval.
        let fresh_reg = new_registry();
        let (tx1, mut rx1) = tokio::sync::mpsc::unbounded_channel();
        let gw1 = GatewaySender::new(tx1);
        let parked = reemit_parked_interactions(&host, &fresh_reg, &sid, &gw1)
            .await
            .unwrap();
        assert_eq!(parked.len(), 1);
        assert_eq!(
            fresh_reg.lock().unwrap().get("plan-call-1"),
            Some(&PendingKind::PlanApproval)
        );
        let _ = rx1.try_recv().unwrap(); // PendingInteraction

        // Answering after reconnect settles the original step and dismisses the registry entry.
        settle_parked_interaction(
            &host,
            &fresh_reg,
            &gw1,
            &sid,
            &parked[0],
            "plan-resume-1",
            Some(br#"{"outcome":"approved"}"#),
        )
        .await;
        assert!(fresh_reg.lock().unwrap().is_empty());
        let resolved_msg = rx1.try_recv().unwrap();
        match resolved_msg {
            xai_acp_lib::AcpClientMessage::ExtNotification(notif) => {
                let parsed: SessionNotification =
                    serde_json::from_str(notif.params.get()).unwrap();
                assert!(matches!(
                    parsed.update,
                    XaiSessionUpdate::InteractionResolved { tool_call_id }
                        if tool_call_id == "plan-call-1"
                ));
            }
            other => panic!("expected InteractionResolved notification, got {other:?}"),
        }

        // Second reconnect must see ZERO parked interactions.
        let reg2 = new_registry();
        let (tx2, mut rx2) = tokio::sync::mpsc::unbounded_channel();
        let gw2 = GatewaySender::new(tx2);
        let parked_after = reemit_parked_interactions(&host, &reg2, &sid, &gw2)
            .await
            .unwrap();
        assert!(parked_after.is_empty());
        assert!(reg2.lock().unwrap().is_empty());
        assert!(rx2.try_recv().is_err());
    }

    #[tokio::test]
    async fn guard_cancel_settles_both_child_and_parent_mirrors_without_ghost_reconnect() {
        use crate::session::persistence::store_actor::tests::test_store;

        let (_parent_home, parent_handle, _parent_chat, _parent_dir) = test_store().await;
        let (_child_home, child_handle, _child_chat, _child_dir) = test_store().await;
        let parent_host = SessionScriptReplayHost::new(parent_handle.tx.clone());
        let child_host = SessionScriptReplayHost::new(child_handle.tx.clone());

        let parent_reg = new_registry();
        let parent_sid = acp::SessionId::new("parent-cancel");
        let (gw_tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let gw = GatewaySender::new(gw_tx);

        let target = PendingInteractionTarget::for_child(
            parent_reg.clone(),
            parent_sid,
            "child-elicit-1".into(),
        )
        .with_optional_replay_host(Some(child_host.clone()))
        .with_optional_parent_mirror(Some(parent_host.clone()));

        let guard = target
            .prepare("elicit-call-1", PendingKind::McpElicitation)
            .park_and_arm(gw, "elicit-call-1", None, br#"{"message":"token"}"#)
            .await;
        assert_eq!(child_host.parked_human_interactions().await.unwrap().len(), 1);
        assert_eq!(parent_host.parked_human_interactions().await.unwrap().len(), 1);

        guard.cancel("server cancelled elicitation").await;

        assert!(child_host.parked_human_interactions().await.unwrap().is_empty());
        assert!(parent_host.parked_human_interactions().await.unwrap().is_empty());
        assert!(parent_reg.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn guard_drop_on_turn_abort_cancels_and_settles_without_ghost_reconnect_while_disarm_preserves_park()
    {
        use crate::session::persistence::{
            TestGrokHomeGuard,
            store_actor::{self, tests::test_store},
        };
        use crate::session::storage::journal_v2;

        let (parent_home, parent_handle, _parent_chat, parent_dir) = test_store().await;
        let _parent_guard = TestGrokHomeGuard::set(parent_home.path());
        let (_child_home, child_handle, _child_chat, _child_dir) = test_store().await;
        let parent_host = SessionScriptReplayHost::new(parent_handle.tx.clone());
        let child_host = SessionScriptReplayHost::new(child_handle.tx.clone());

        let reg = new_registry();
        let sid = acp::SessionId::new("abort-drop-root");
        let (gw_tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let gw = GatewaySender::new(gw_tx);

        let root_target = PendingInteractionTarget::root(reg.clone(), sid.clone())
            .with_optional_replay_host(Some(parent_host.clone()));
        let child_target = PendingInteractionTarget::for_child(
            reg.clone(),
            sid.clone(),
            "child-abort-1".into(),
        )
        .with_optional_replay_host(Some(child_host.clone()))
        .with_optional_parent_mirror(Some(parent_host.clone()));

        // Park tool Permission, MCP file-input Permission, PlanApproval, and child mirrored Permission.
        let perm_guard = root_target
            .prepare("perm-abort", PendingKind::Permission)
            .park_and_arm(gw.clone(), "perm-abort", None, br#"{"tool":"bash"}"#)
            .await;
        let mcp_perm_guard = root_target
            .prepare("mcp-perm-abort", PendingKind::Permission)
            .park_and_arm(gw.clone(), "mcp-perm-abort", None, br#"{"source_file":"a.txt"}"#)
            .await;
        let plan_abort_guard = root_target
            .prepare("plan-abort", PendingKind::PlanApproval)
            .park_and_arm(
                gw.clone(),
                "plan-abort",
                None,
                br#"{"sessionId":"abort-drop-root","toolCallId":"plan-abort","planContent":"1. Aborted"}"#,
            )
            .await;
        let child_perm_guard = child_target
            .prepare("child-perm-abort", PendingKind::Permission)
            .park_and_arm(gw.clone(), "child-perm-abort", None, br#"{"tool":"child_bash"}"#)
            .await;
        // Also park a PlanApproval that simulates a client disconnect (explicitly disarmed).
        let plan_disconnect_guard = root_target
            .prepare("plan-disconnect", PendingKind::PlanApproval)
            .park_and_arm(
                gw.clone(),
                "plan-disconnect",
                None,
                br#"{"sessionId":"abort-drop-root","toolCallId":"plan-disconnect","planContent":"1. Keep"}"#,
            )
            .await;

        assert_eq!(parent_host.parked_human_interactions().await.unwrap().len(), 5);
        assert_eq!(child_host.parked_human_interactions().await.unwrap().len(), 1);

        // Simulate turn abort by dropping the 4 guards without resolve/cancel.
        drop(perm_guard);
        drop(mcp_perm_guard);
        drop(plan_abort_guard);
        drop(child_perm_guard);
        // Simulate client disconnect by disarming durable park on the 5th guard.
        plan_disconnect_guard.disarm_durable_park();

        // In-memory registry must be completely cleared.
        assert!(reg.lock().unwrap().is_empty());

        // Child host must have zero parked dialogs remaining.
        assert!(child_host.parked_human_interactions().await.unwrap().is_empty());

        // Parent host reconnect must see ONLY `plan-disconnect`, with zero ghost aborted dialogs.
        let fresh_reg = new_registry();
        let (reemit_tx, _reemit_rx) = tokio::sync::mpsc::unbounded_channel();
        let reemit_gw = GatewaySender::new(reemit_tx);
        let parked = reemit_parked_interactions(&parent_host, &fresh_reg, &sid, &reemit_gw)
            .await
            .unwrap();
        assert_eq!(parked.len(), 1);
        assert_eq!(parked[0].interaction_id, "plan-disconnect");

        // Verify persistence across writer handover / restart on disk as well.
        store_actor::retire_writer(&parent_handle.tx);
        drop(parent_handle);
        tokio::task::yield_now().await;

        let recovered_journal = journal_v2::Journal::acquire(&parent_dir).unwrap();
        let fold = recovered_journal.lock().unwrap().step_state();
        let parked_ids: Vec<String> = fold
            .steps
            .values()
            .filter_map(|record| {
                if record.phase == xai_grok_session_kernel::step_fold::StepPhase::Parked
                    && let Some(xai_grok_session_kernel::frame::ParkReason::HumanInteraction {
                        interaction_id,
                        ..
                    }) = &record.park_reason
                {
                    Some(interaction_id.clone())
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(parked_ids, vec!["plan-disconnect".to_owned()]);
    }

    #[tokio::test]
    async fn park_and_arm_drop_mid_parent_mirror_cancels_already_parked_own_step() {
        use crate::session::persistence::store_actor::tests::test_store;

        let (_child_home, child_handle, _child_chat, _child_dir) = test_store().await;
        let child_host = SessionScriptReplayHost::new(child_handle.tx.clone());
        // Stalled parent persistence channel (no actor draining it yet) so `parent_host` awaits
        // after `own` has already committed `StepParked`.
        let (stalled_parent_tx, mut stalled_parent_rx) = tokio::sync::mpsc::unbounded_channel();
        let stalled_parent_host = SessionScriptReplayHost::new(stalled_parent_tx);

        let reg = new_registry();
        let sid = acp::SessionId::new("abort-mid-park-root");
        let (gw_tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let gw = GatewaySender::new(gw_tx);

        let child_target = PendingInteractionTarget::for_child(
            reg.clone(),
            sid.clone(),
            "child-mid-park".into(),
        )
        .with_optional_replay_host(Some(child_host.clone()))
        .with_optional_parent_mirror(Some(stalled_parent_host));

        let mut park_fut = Box::pin(
            child_target
                .prepare("child-perm-mid-park", PendingKind::Permission)
                .park_and_arm(gw, "child-perm-mid-park", None, br#"{"tool":"bash"}"#),
        );

        // Drive until `own` has parked and `park_and_arm` has moved on to sending its first
        // persistence op to `parent_host`.
        tokio::select! {
            _ = &mut park_fut => panic!("park_and_arm should stall on parent_host"),
            msg = stalled_parent_rx.recv() => {
                assert!(msg.is_some(), "expected parent_host op after own park");
            }
        }
        assert_eq!(
            child_host.parked_human_interactions().await.unwrap().len(),
            1,
            "own step should already be parked before abort"
        );

        // Abort the turn by dropping `park_and_arm` mid-await.
        drop(park_fut);

        assert!(
            child_host.parked_human_interactions().await.unwrap().is_empty(),
            "dropping park_and_arm mid-parent-park must cancel and settle own StepParked"
        );
        assert!(reg.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn f07_cancel_orphaned_parked_interaction_clears_without_wedging_pending() {
        use crate::session::persistence::{TestGrokHomeGuard, store_actor::tests::test_store};

        let (home, handle, _chat, _dir) = test_store().await;
        let _guard = TestGrokHomeGuard::set(home.path());
        let host = SessionScriptReplayHost::new(handle.tx.clone());
        let reg = new_registry();
        let sid = acp::SessionId::new("orphan-perm-root");
        let (gw_tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let gw = GatewaySender::new(gw_tx);

        // Simulate a process crash after parking a Permission interaction.
        let target = PendingInteractionTarget::root(reg.clone(), sid.clone())
            .with_optional_replay_host(Some(host.clone()));
        let guard = target
            .prepare("perm-crash-1", PendingKind::Permission)
            .park_and_arm(gw, "perm-crash-1", None, br#"{"tool":"bash"}"#)
            .await;
        guard.disarm_durable_park();

        let parked = host.parked_human_interactions().await.unwrap();
        assert_eq!(parked.len(), 1);
        cancel_orphaned_parked_interaction(&host, &parked[0], "orphaned on reconnect")
            .await
            .unwrap();
        assert!(host.parked_human_interactions().await.unwrap().is_empty());
        assert!(reg.lock().unwrap().is_empty());
    }
}
