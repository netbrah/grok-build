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

/// Construct via [`SamplerActor::spawn`]; the returned [`SamplerHandle`] is the only supported way to interact with it.
pub struct SamplerActor {
    cmd_rx: mpsc::UnboundedReceiver<SamplerCommand>,
    event_tx: mpsc::UnboundedSender<SamplingEvent>,
    state: ActorState,
    /// The actor's run loop selects on `cmd_rx.recv()` and `tasks.join_next()`.
    /// A finished task returns its `RequestId` (for `active_requests` cleanup) and the
    /// `<multi_agent_mode>` anchor as it stands after the egress (STABLE-REMINDER-1,
    /// apex-ayl.110 — written back to the per-session state on join).
    tasks: JoinSet<(RequestId, Option<MultiAgentModeAnchor>)>,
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
                        Ok((request_id, anchor)) => {
                            // Task finished normally; remove from active set unless the user has already cancelled it (Cancel removes it too)
                            self.state.remove(&request_id);
                            // STABLE-REMINDER-1 (apex-ayl.110): the request owned the
                            // per-session `<multi_agent_mode>` anchor for the life of its
                            // egress; write the post-egress state back (unchanged for
                            // requests that never reached the responses seam).
                            self.state.multi_agent_mode_anchor = anchor;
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
        request: Box<xai_grok_sampling_types::ConversationRequest>,
        config: Option<Box<SamplerConfig>>,
        completion_tx: Option<tokio::sync::oneshot::Sender<crate::handle::CollectedSamplingResult>>,
        native: Option<request_task::NativeCaptureSubmission>,
    ) {
        let cancel_token = CancellationToken::new();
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
        let event_tx = self.event_tx.clone();
        let retry_policy = self.state.retry_policy.clone();
        let request_inner = *request;
        match native {
            Some(mut submission) => self.tasks.spawn(async move {
                request_task::run_request_task_with_native_capture(
                    request_id,
                    request_inner,
                    effective_config,
                    retry_policy,
                    event_tx,
                    cancel_token,
                    completion_tx,
                    multi_agent_mode_anchor,
                    submission.lease.take(),
                )
                .await
            }),
            None => self.tasks.spawn(request_task::run_request_task(
                request_id,
                request_inner,
                effective_config,
                retry_policy,
                event_tx,
                cancel_token,
                completion_tx,
                multi_agent_mode_anchor,
            )),
        };
    }

    fn handle_command(&mut self, cmd: SamplerCommand) {
        match cmd {
            SamplerCommand::Submit {
                request_id,
                request,
                config,
                completion_tx,
            } => {
                self.start_request(request_id, request, config, completion_tx, None);
            }
            SamplerCommand::SubmitNativeCapture {
                request_id,
                request,
                config,
                completion_tx,
                lease,
            } => {
                self.start_request(request_id, request, config, completion_tx, Some(lease));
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
