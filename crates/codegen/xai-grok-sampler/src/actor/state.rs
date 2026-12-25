//! All fields are touched only from the actor task, which processes one command at a time, so no mutex or atomic synchronization is needed.

use std::collections::HashMap;

use tokio_util::sync::CancellationToken;

use crate::config::{RetryPolicy, SamplerConfig};
use crate::provider::MultiAgentModeAnchor;
use crate::types::RequestId;
use crate::ws_responses::{SharedWsFallback, WsResponsesSession};

/// `cancel_token` is owned by the actor (cloned into the spawned per-request task).
/// The completion oneshot is moved into the per-request task at spawn time and is therefore not stored here.
pub(crate) struct ActiveRequest {
    pub(crate) cancel_token: CancellationToken,
}

pub(crate) struct ActorState {
    pub(crate) active_requests: HashMap<RequestId, ActiveRequest>,
    pub(crate) config: SamplerConfig,
    pub(crate) retry_policy: RetryPolicy,
    /// STABLE-REMINDER-1 (apex-ayl.110): the per-session `<multi_agent_mode>`
    /// anchor (in-memory only, never persisted). The actor owns it; each
    /// request task borrows it for the life of the egress and returns it,
    /// so the anchor survives across requests for the life of the session.
    pub(crate) multi_agent_mode_anchor: Option<MultiAgentModeAnchor>,
    /// Ephemeral session-scoped OpenAI Responses WebSocket v2 transport state
    /// (in-memory only, never persisted in `SessionJournal` v2 or `SessionStoreActor`).
    /// Borrowed by each request task for the turn and returned on join.
    pub(crate) ws_session: Option<WsResponsesSession>,
    /// Shared session-scoped fallback latch so concurrent requests on one actor
    /// never drop a `DisabledForSession` transition regardless of join order.
    pub(crate) ws_fallback: SharedWsFallback,
}

impl ActorState {
    pub(crate) fn new(config: SamplerConfig, retry_policy: RetryPolicy) -> Self {
        Self {
            active_requests: HashMap::new(),
            config,
            retry_policy,
            multi_agent_mode_anchor: None,
            ws_session: None,
            ws_fallback: WsResponsesSession::new_shared_fallback(),
        }
    }

    /// Returns the previous entry if the same `request_id` was already in flight (callers should cancel the previous token before overwriting).
    pub(crate) fn register(
        &mut self,
        request_id: RequestId,
        active: ActiveRequest,
    ) -> Option<ActiveRequest> {
        self.active_requests.insert(request_id, active)
    }

    /// Remove a request from the active set without cancelling its token.
    /// The actor calls this when a per-request task exits normally.
    pub(crate) fn remove(&mut self, request_id: &RequestId) -> Option<ActiveRequest> {
        self.active_requests.remove(request_id)
    }

    /// Cancel and remove an in-flight request.
    pub(crate) fn cancel(&mut self, request_id: &RequestId) -> bool {
        if let Some(active) = self.active_requests.remove(request_id) {
            active.cancel_token.cancel();
            true
        } else {
            false
        }
    }

    /// Replace the default config.
    /// The next request submitted without an override will use this.
    pub(crate) fn update_config(&mut self, config: SamplerConfig) {
        self.config = config;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> SamplerConfig {
        SamplerConfig {
            base_url: "https://example.test".into(),
            model: "test-model".into(),
            context_window: 8192,
            ..Default::default()
        }
    }

    #[test]
    fn cancel_unknown_request_returns_false() {
        let mut state = ActorState::new(cfg(), RetryPolicy::default());
        assert!(!state.cancel(&RequestId::from("unknown")));
    }

    #[test]
    fn register_then_cancel_removes() {
        let mut state = ActorState::new(cfg(), RetryPolicy::default());
        let id = RequestId::from("req-1");
        state.register(
            id.clone(),
            ActiveRequest {
                cancel_token: CancellationToken::new(),
            },
        );
        assert_eq!(state.active_requests.len(), 1);
        assert!(state.cancel(&id));
        assert_eq!(state.active_requests.len(), 0);
    }

    #[test]
    fn register_returns_previous_when_same_id() {
        let mut state = ActorState::new(cfg(), RetryPolicy::default());
        let id = RequestId::from("req-1");
        let first = ActiveRequest {
            cancel_token: CancellationToken::new(),
        };
        let second = ActiveRequest {
            cancel_token: CancellationToken::new(),
        };
        assert!(state.register(id.clone(), first).is_none());
        assert!(state.register(id.clone(), second).is_some());
    }
}
