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
}

impl PendingInteractionTarget {
    pub(crate) fn root(pending: PendingInteractions, session_id: acp::SessionId) -> Self {
        Self {
            pending,
            session_id,
            child_session_id: None,
            call_instance_seq: Arc::new(std::sync::atomic::AtomicU64::new(0)),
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
        }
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
            key,
            kind,
        }
    }
}

/// Prepared `(parent_session_id, correlated_key)` for a single pending dialog instance.
pub(crate) struct PendingInteractionReservation {
    pending: PendingInteractions,
    session_id: acp::SessionId,
    key: String,
    kind: PendingKind,
}

impl PendingInteractionReservation {
    pub(crate) fn session_id(&self) -> &acp::SessionId {
        &self.session_id
    }

    pub(crate) fn key(&self) -> &str {
        &self.key
    }

    pub(crate) fn arm(self, gateway: GatewaySender) -> PendingInteractionGuard {
        PendingInteractionGuard::new(
            self.pending,
            gateway,
            self.session_id,
            self.key,
            self.kind,
        )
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
        }
    }
}

impl Drop for PendingInteractionGuard {
    fn drop(&mut self) {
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
}
