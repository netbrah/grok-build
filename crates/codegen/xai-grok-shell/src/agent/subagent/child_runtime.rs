use tokio::sync::mpsc;
use xai_grok_tools::implementations::grok_build::task::coordinator::{
    ActiveMessageAdmission, ChildControl, LocalBoxFuture, SendBoxFuture, SubagentProgress,
};
use xai_grok_tools::implementations::grok_build::task::types::{
    ActiveAgentMessageDelivery, AgentMailboxMessage,
};
use xai_message_delivery_core::DeliveryEnvelope;

use super::prompt_turn_receipt::{PromptTurnReceipt, cancel_shell_child_turn};
use crate::session::{SessionCommand, SessionThread};

/// Shell runtime handle retained while a child is active.
pub(crate) struct NativeShellChildRuntime {
    pub(super) lifecycle: Option<super::lifecycle::WorkerLifecycle>,
    pub(crate) child_cmd_tx: mpsc::UnboundedSender<SessionCommand>,
    pub(crate) message_delivery: crate::session::message_delivery::MessageDeliveryHandle,
    pub(crate) active_message_target_session_id: String,
    pub(crate) active_message_target_agent_id: xai_message_delivery_core::AgentId,
    pub(crate) active_message_target_generation:
        xai_grok_tools::implementations::grok_build::task::root_control::AgentMessageGeneration,
    pub(crate) child_signals: crate::session::signals::SessionSignalsHandle,
    /// Held by the worker until promotion succeeds.
    /// `None` means the caller still owns the join handle, so a cancel during promotion can wait for the actor to exit.
    pub(crate) _child_thread: Option<SessionThread>,
    pub(crate) receipt_sink: mpsc::Sender<PromptTurnReceipt>,
    #[cfg(test)]
    pub(crate) force_queue_envelope: bool,
    pub(crate) active_message_parent_session_id: String,
    pub(crate) active_message_parent_prompt_index: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

pub(super) fn interrupt_turn(child_cmd_tx: &mpsc::UnboundedSender<SessionCommand>) -> bool {
    child_cmd_tx
        .send(SessionCommand::Cancel(crate::session::CancelOptions {
            cancel_subagents: false,
            kill_background_tasks: false,
            ..Default::default()
        }))
        .is_ok()
}

impl ChildControl for NativeShellChildRuntime {
    type ProgressFuture = LocalBoxFuture<SubagentProgress>;

    fn progress(&self) -> Self::ProgressFuture {
        let signals = self.child_signals.clone();
        Box::pin(async move {
            signals
                .snapshot()
                .await
                .map(|snapshot| SubagentProgress {
                    turn_count: snapshot.turn_count,
                    tool_call_count: snapshot.tool_call_count,
                    tokens_used: snapshot.context_tokens_used,
                    context_window_tokens: snapshot.context_window_tokens,
                    context_usage_pct: snapshot.context_window_usage,
                    tools_used: snapshot.tools_used,
                    error_count: snapshot.error_count,
                })
                .unwrap_or_default()
        })
    }

    fn send_active_message(
        &self,
        delivery: ActiveAgentMessageDelivery,
    ) -> SendBoxFuture<ActiveMessageAdmission> {
        let message_delivery = self.message_delivery.clone();
        let receipt_sink = self.receipt_sink.clone();
        let message = delivery.message();
        let envelope = DeliveryEnvelope::from_agent(
            {
                #[cfg(test)]
                if self.force_queue_envelope {
                    xai_message_delivery_core::Operation::Queue
                } else {
                    xai_message_delivery_core::Operation::from(delivery.operation())
                }
                #[cfg(not(test))]
                xai_message_delivery_core::Operation::from(delivery.operation())
            },
            message.text.clone(),
            crate::session::message_delivery::agent_delivery_identity(message.message_id.clone()),
            crate::session::message_delivery::CoordinatorAgentDeliveryGrant::new(
                self.active_message_target_session_id.clone(),
                self.active_message_target_agent_id.clone(),
                self.active_message_target_generation,
                delivery,
            ),
        );
        let parent_prompt_index = self
            .active_message_parent_prompt_index
            .load(std::sync::atomic::Ordering::Acquire);
        let parent_telemetry_ctx = xai_grok_telemetry::TelemetryCtx::new(
            self.active_message_parent_session_id.clone(),
            std::sync::Arc::new(tokio::sync::Mutex::new(parent_prompt_index)),
        );
        let lifecycle = self.lifecycle.clone();
        Box::pin(async move {
            let admission = message_delivery
                .send(envelope, receipt_sink, parent_telemetry_ctx)
                .await;
            if matches!(admission, ActiveMessageAdmission::Admitted)
                && let Some(worker) = lifecycle
            {
                worker.work();
            }
            admission
        })
    }

    fn cancel(&self) {
        cancel_shell_child_turn(&self.child_cmd_tx);
    }

    fn interrupt(&self) -> bool {
        interrupt_turn(&self.child_cmd_tx)
    }

    fn accepts_native_message(&self, message: &AgentMailboxMessage) -> bool {
        // WT adaptation: no codex wire under the proxy, so `encrypted` is
        // always false (spec D-3); a native message is acceptable unless it is
        // marked encrypted (the encrypted carrier is never armed, F3 out).
        !message.native.as_ref().is_some_and(|native| native.encrypted)
    }

    fn deliver_initial_message(&self, message: &AgentMailboxMessage) -> bool {
        if !self.accepts_native_message(message) {
            return false;
        }
        let sent = self
            .child_cmd_tx
            .send(SessionCommand::AgentMessage {
                message: message.clone(),
            })
            .is_ok();
        if sent && let Some(worker) = &self.lifecycle {
            worker.work();
        }
        sent
    }

    fn deliver_followup(&self, message: &AgentMailboxMessage) -> bool {
        // WT adaptation: the source additionally required the child to hold a
        // live prompt before accepting a steer; the shell child runtime has no
        // prompt-id field, and the session actor queues a not-yet-running
        // delivery, so the readiness gate is dropped (command-channel delivery
        // is lossless). Encrypted follow-ups are still rejected.
        if message.native.as_ref().is_some_and(|native| native.encrypted) {
            return false;
        }
        self.deliver_initial_message(message)
    }
}

const SESSION_THREAD_EXIT_POLL: std::time::Duration = std::time::Duration::from_millis(10);

/// How long to wait for an unpromoted child actor to exit after cancel and shutdown.
pub(crate) const UNPROMOTED_SESSION_THREAD_EXIT_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(5);

/// Polls `SessionThread::is_finished` until the actor thread exits or `timeout` elapses.
/// A `timeout` of `Duration::ZERO` checks once and never sleeps.
pub(crate) async fn await_session_thread_exit(
    thread: &SessionThread,
    timeout: std::time::Duration,
) -> bool {
    if thread.is_finished() {
        return true;
    }
    if timeout.is_zero() {
        return false;
    }
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return thread.is_finished();
        }
        tokio::time::sleep(remaining.min(SESSION_THREAD_EXIT_POLL)).await;
        if thread.is_finished() {
            return true;
        }
    }
}

pub(crate) enum ShellChildRuntime {
    Native(NativeShellChildRuntime),
    Mod(xai_grok_mods::ModChildControl),
}

const _: fn() = || {
    fn assert_send<T: Send>() {}
    assert_send::<ShellChildRuntime>();
};

impl ChildControl for ShellChildRuntime {
    type ProgressFuture = LocalBoxFuture<SubagentProgress>;

    fn progress(&self) -> Self::ProgressFuture {
        match self { Self::Native(c) => c.progress(), Self::Mod(c) => c.progress() }
    }

    fn send_active_message(
        &self,
        d: ActiveAgentMessageDelivery,
    ) -> SendBoxFuture<ActiveMessageAdmission> {
        match self { Self::Native(c) => c.send_active_message(d), Self::Mod(c) => c.send_active_message(d) }
    }

    fn cancel(&self) {
        match self { Self::Native(c) => c.cancel(), Self::Mod(c) => c.cancel() }
    }

    fn interrupt(&self) -> bool {
        match self { Self::Native(c) => c.interrupt(), Self::Mod(c) => c.interrupt() }
    }

    fn accepts_native_message(&self, m: &AgentMailboxMessage) -> bool {
        match self { Self::Native(c) => c.accepts_native_message(m), Self::Mod(c) => c.accepts_native_message(m) }
    }

    fn deliver_initial_message(&self, m: &AgentMailboxMessage) -> bool {
        match self { Self::Native(c) => c.deliver_initial_message(m), Self::Mod(c) => c.deliver_initial_message(m) }
    }

    fn deliver_followup(&self, m: &AgentMailboxMessage) -> bool {
        match self { Self::Native(c) => c.deliver_followup(m), Self::Mod(c) => c.deliver_followup(m) }
    }
}

/// Whether an unpromoted child may drop its worktree and workspace binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UnpromotedResourceFate {
    Release,
    Preserve,
}

impl UnpromotedResourceFate {
    pub(crate) fn from_thread_exit(exited: bool) -> Self {
        if exited {
            Self::Release
        } else {
            Self::Preserve
        }
    }

    pub(crate) fn should_release(self) -> bool {
        matches!(self, Self::Release)
    }
}

#[cfg(test)]
#[path = "child_runtime_tests.rs"]
mod tests;
