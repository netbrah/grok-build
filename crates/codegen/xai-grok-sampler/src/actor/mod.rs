//! The actor task itself is single-threaded: it processes one command at a time.
//! The actual streaming work happens in `tokio::spawn` per-request tasks, so multiple requests can be in flight concurrently.

pub(crate) mod request_metadata;
pub(crate) mod request_task;
pub(crate) mod state;

use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::commands::SamplerCommand;
use crate::config::{RetryPolicy, SamplerConfig};
use crate::provider::MultiAgentModeAnchor;
use crate::events::SamplingEvent;
use crate::handle::SamplerHandle;
use state::{ActiveRequest, ActorState};

use crate::types::RequestId;
use crate::ws_responses::WsResponsesSession;

/// Construct via [`SamplerActor::spawn`]; the returned [`SamplerHandle`] is the only supported way to interact with it.
pub struct SamplerActor {
    cmd_rx: mpsc::UnboundedReceiver<SamplerCommand>,
    event_tx: mpsc::UnboundedSender<SamplingEvent>,
    state: ActorState,
    /// The actor's run loop selects on `cmd_rx.recv()` and `tasks.join_next()`.
    /// A finished task returns its `RequestId` (for `active_requests` cleanup),
    /// the `<multi_agent_mode>` anchor as it stands after the egress, and the
    /// ephemeral `WsResponsesSession` (written back to in-memory actor state on join).
    tasks: JoinSet<(
        RequestId,
        Option<MultiAgentModeAnchor>,
        Option<WsResponsesSession>,
        CancellationToken,
    )>,
}

impl SamplerActor {
    /// Spawn the actor on the current tokio runtime and return a handle.
    /// The actor stops when the returned handle (and all its clones) are dropped.
    pub fn spawn(
        mut config: SamplerConfig,
        retry_policy: RetryPolicy,
        event_tx: mpsc::UnboundedSender<SamplingEvent>,
    ) -> SamplerHandle {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        config.session_betas = config.session_betas.fresh_session();
        let handle = SamplerHandle::new(cmd_tx).with_session_betas(config.session_betas.clone());
        let actor = Self {
            cmd_rx,
            event_tx,
            state: ActorState::new(config, retry_policy),
            tasks: JoinSet::new(),
        };
        tokio::spawn(actor.run());
        handle
    }

    async fn run(mut self) {
        loop {
            tokio::select! {
                biased;
                // Prefer cleaning up finished tasks before processing new commands, so `active_requests` does not stay stale longer than necessary
                Some(joined) = self.tasks.join_next(), if !self.tasks.is_empty() => {
                    match joined {
                        Ok((request_id, anchor, ws_session, token)) => {
                            // A replacement with the same ID owns its own live token.
                            if token.is_cancelled() && self.state.active_requests.get(&request_id)
                                .is_some_and(|active| !active.cancel_token.is_cancelled())
                            {
                                continue;
                            }
                            self.state.remove(&request_id);
                            // STABLE-REMINDER-1 (apex-ayl.110): the request owned the
                            // per-session `<multi_agent_mode>` anchor for the life of its
                            // egress; write the post-egress state back (unchanged for
                            // requests that never reached the responses seam).
                            self.state.config.session_betas.prefix.publish_if_current(&token, || {
                                self.state.multi_agent_mode_anchor = anchor;
                            });
                            if let Some(ws_session) = ws_session
                                && self.state.ws_session.is_none()
                            {
                                self.state.ws_session = Some(ws_session);
                            }
                        }
                        Err(join_err) => {
                            tracing::warn!(
                                error = %join_err,
                                "request task panicked or was aborted"
                            );
                        }
                    }
                }
                cmd = self.cmd_rx.recv() => {
                    match cmd {
                        Some(cmd) => self.handle_command(cmd),
                        None => break, // all handles dropped
                    }
                }
            }
        }

        // Cancel any still-running tasks before exiting so they don't leak
        // The cancellation token shutdown is best-effort
        for (_, active) in self.state.active_requests.drain() {
            active.cancel_token.cancel();
        }
        self.tasks.shutdown().await;
    }

    fn start_request(
        &mut self,
        request_id: RequestId,
        cancel_token: CancellationToken,
        request: Box<xai_grok_sampling_types::ConversationRequest>,
        config: Option<Box<SamplerConfig>>,
        completion_tx: Option<tokio::sync::oneshot::Sender<crate::handle::CollectedSamplingResult>>,
    ) {
        let active = ActiveRequest {
            cancel_token: cancel_token.clone(),
        };
        if let Some(prev) = self.state.register(request_id.clone(), active) {
            // Caller submitted a duplicate id; cancel the previous one so we don't leak its task
            prev.cancel_token.cancel();
        }
        let effective_config = match config {
            Some(mut config) => {
                config.inherit_session_betas(&self.state.config);
                *config
            }
            None => self.state.config.clone(),
        };
        // STABLE-REMINDER-1 (apex-ayl.110): the task owns a clone of the
        // per-session `<multi_agent_mode>` anchor; its write-back on join is
        // authoritative (in-memory only, never persisted).
        let multi_agent_mode_anchor = self.state.multi_agent_mode_anchor.clone();
        let ws_session = self.state.ws_session.take().or_else(|| {
            effective_config
                .ws_config
                .enabled
                .then(|| WsResponsesSession::with_shared_fallback(std::sync::Arc::clone(&self.state.ws_fallback)))
        });
        let event_tx = self.event_tx.clone();
        let retry_policy = self.state.retry_policy.clone();
        let request_inner = *request;
        let task = request_task::run_request_task(
            request_id,
            request_inner,
            effective_config,
            retry_policy,
            event_tx,
            cancel_token.clone(),
            completion_tx,
            multi_agent_mode_anchor,
            ws_session,
        );
        self.tasks.spawn(async move {
            let (id, anchor, ws_session) = task.await;
            (id, anchor, ws_session, cancel_token)
        });
    }

    fn handle_command(&mut self, cmd: SamplerCommand) {
        match cmd {
            SamplerCommand::Submit {
                request_id,
                cancel_token,
                request,
                config,
                completion_tx,
            } => {
                self.start_request(request_id, cancel_token, request, config, completion_tx);
            }
            SamplerCommand::Cancel { request_id } => {
                self.state.cancel(&request_id);
            }
            SamplerCommand::UpdateConfig { mut config } => {
                config.session_betas = self.state.config.session_betas.clone();
                self.state.update_config(*config);
            }
            SamplerCommand::IsActive { request_id, reply } => {
                let _ = reply.send(self.state.active_requests.contains_key(&request_id));
            }
            SamplerCommand::ActiveCount { reply } => {
                let _ = reply.send(self.state.active_requests.len());
            }
        }
    }
}
