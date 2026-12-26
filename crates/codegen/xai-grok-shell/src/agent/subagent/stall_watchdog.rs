//! Detect a lack of worker movement independently of the UI heartbeat.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::{sync::mpsc, time::Instant};
use tokio_util::task::AbortOnDropHandle;
use xai_grok_mods::ModChildControl;
use xai_grok_tools::implementations::grok_build::task::coordinator::ChildControl;

use super::PROGRESS_PUBLISH_INTERVAL;
use super::child_runtime::interrupt_turn;
use super::lifecycle::WorkerLifecycle;
use crate::session::pending_interaction::PendingInteractions;
use crate::session::signals::SessionSignalsHandle;
use crate::session::{SessionCommand, SessionHandle};
use crate::tools::tool_context::BlockingWaitState;

/// Capture only the handles needed by this attempt. In particular, no local
/// ChildControl::ProgressFuture or session actor crosses the executor boundary.
#[derive(Clone)]
pub(super) enum WorkerControl {
    Native {
        tx: mpsc::UnboundedSender<SessionCommand>,
        signals: SessionSignalsHandle,
        prompt: Arc<Mutex<Option<String>>>,
        waits: Arc<BlockingWaitState>,
        pending: PendingInteractions,
        parent_pending: Option<PendingInteractions>,
        child_prefix: String,
    },
    Mod(ModChildControl),
}

impl WorkerControl {
    pub(super) fn native(
        child: &SessionHandle,
        parent_pending: Option<PendingInteractions>,
    ) -> Self {
        Self::Native {
            tx: child.cmd_tx.clone(),
            signals: child.signals_handle.clone(),
            prompt: child.current_prompt_id.clone(),
            waits: child.tool_context.blocking_wait_depth.clone(),
            pending: child.pending_interactions.clone(),
            parent_pending,
            child_prefix: format!("subagent:{}:", child.info.id.0),
        }
    }

    pub(super) fn remind(
        &self,
        attempt: &str,
        deadline: Instant,
        reminder: SessionCommand,
    ) -> bool {
        match self {
            Self::Native { tx, .. } => tx.send(reminder).is_ok(),
            Self::Mod(control) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                !remaining.is_zero()
                    && control.remind_time_limit(
                        attempt,
                        u64::try_from(remaining.as_millis())
                            .unwrap_or(u64::MAX)
                            .max(1),
                    )
            }
        }
    }

    /// A missing prompt means the actor is queued or between turns. Reverse
    /// requests live on the parent, under a child-specific key.
    fn runtime_revision(&self) -> Option<u64> {
        let Self::Native {
            signals,
            prompt,
            waits,
            pending,
            parent_pending,
            child_prefix,
            ..
        } = self
        else {
            // Sidecars report movement directly through ModHost.
            return Some(0);
        };
        let (revision, queued) = signals.worker_activity();
        if queued
            || waits.depth() > 0
            || prompt.lock().unwrap_or_else(|e| e.into_inner()).is_none()
            || !pending.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
            || parent_pending.as_ref().is_some_and(|pending| {
                pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .keys()
                    .any(|key| key.starts_with(child_prefix))
            })
        {
            return None;
        }
        Some(revision)
    }

    async fn inspect(&self) {
        let progress = match self {
            Self::Native { signals, .. } => signals
                .snapshot()
                .await
                .map(|s| (s.turn_count, s.tool_call_count, s.context_tokens_used)),
            Self::Mod(control) => {
                let p = control.progress_snapshot();
                Some((p.turn_count, p.tool_call_count, p.tokens_used))
            }
        };
        tracing::warn!(
            ?progress,
            "worker made no progress during the stall interval"
        );
    }

    fn interrupt(&self) -> bool {
        match self {
            Self::Native { tx, .. } => interrupt_turn(tx),
            Self::Mod(control) => control.interrupt(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Action {
    Inspect,
    Interrupt,
    Cancel,
}

type Revision = (u64, u64);

pub(super) struct WorkerStallWatchdog {
    threshold: Duration,
    progress: Option<Revision>,
    since: Instant,
    next: Option<Action>,
}

impl WorkerStallWatchdog {
    fn new(threshold: Duration, progress: Option<Revision>) -> Self {
        Self {
            threshold,
            progress,
            since: Instant::now(),
            next: Some(Action::Inspect),
        }
    }

    fn tick(&mut self, now: Instant, progress: Option<Revision>) -> Option<Action> {
        if progress.is_none() || progress != self.progress {
            self.progress = progress;
            self.since = now;
            self.next = Some(Action::Inspect);
            return None;
        }
        if now.saturating_duration_since(self.since) < self.threshold {
            return None;
        }
        self.since = now;
        let action = self.next?;
        self.next = match action {
            Action::Inspect => Some(Action::Interrupt),
            Action::Interrupt => Some(Action::Cancel),
            Action::Cancel => None,
        };
        Some(action)
    }

    pub(super) fn spawn(
        worker: WorkerLifecycle,
        control: WorkerControl,
        default_secs: u64,
    ) -> Option<AbortOnDropHandle<()>> {
        // Reuse the configured inference idle interval unless the operator
        // sets a worker-specific threshold. Zero disables the watchdog.
        let threshold = std::env::var("GROK_SUBAGENT_STALL_TIMEOUT_MS")
            .ok()
            .and_then(|ms| ms.parse::<u64>().ok())
            .map(Duration::from_millis)
            .unwrap_or(Duration::from_secs(default_secs));
        if threshold.is_zero() {
            return None;
        }
        Some(AbortOnDropHandle::new(tokio::spawn(Self::run(
            worker, control, threshold,
        ))))
    }

    pub(super) async fn run(worker: WorkerLifecycle, control: WorkerControl, threshold: Duration) {
        let stopped = worker.stopped();
        let sample = || worker.revision().zip(control.runtime_revision());
        let mut watchdog = Self::new(threshold, sample());
        let interval = (threshold / 4).clamp(Duration::from_millis(1), PROGRESS_PUBLISH_INTERVAL);
        loop {
            tokio::select! {
                biased;
                _ = stopped.cancelled() => return,
                _ = tokio::time::sleep(interval) => {}
            }
            let progress = sample();
            let Some(action) = watchdog.tick(Instant::now(), progress) else {
                continue;
            };
            let Some((revision, _)) = progress else {
                continue;
            };
            // Recheck after sampling before any control crosses the channel.
            if stopped.is_cancelled() || sample() != progress {
                continue;
            }
            match action {
                Action::Inspect => {
                    let _ = tokio::time::timeout(interval, control.inspect()).await;
                }
                Action::Interrupt => {
                    let sent = control.interrupt();
                    tracing::warn!(sent, "interrupting stalled worker");
                }
                Action::Cancel => {
                    worker.cancel_if_stalled(revision);
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::pending_interaction::PendingKind;

    #[test]
    fn unchanged_heartbeats_escalate_once_with_a_full_interval_between_actions() {
        let threshold = Duration::from_secs(1);
        let progress = Some((3, 7));
        let mut watchdog = WorkerStallWatchdog::new(threshold, progress);
        let start = watchdog.since;
        assert_eq!(watchdog.tick(start + threshold / 2, progress), None);
        assert_eq!(
            watchdog.tick(start + threshold, progress),
            Some(Action::Inspect)
        );
        assert_eq!(
            watchdog.tick(start + threshold * 2, progress),
            Some(Action::Interrupt)
        );
        assert_eq!(
            watchdog.tick(start + threshold * 3, progress),
            Some(Action::Cancel)
        );
        assert_eq!(watchdog.tick(start + threshold * 4, progress), None);
    }

    #[test]
    fn resumed_work_and_suspension_restart_the_watchdog() {
        let threshold = Duration::from_secs(1);
        let mut watchdog = WorkerStallWatchdog::new(threshold, Some((1, 1)));
        let start = watchdog.since;
        assert_eq!(
            watchdog.tick(start + threshold, Some((1, 1))),
            Some(Action::Inspect)
        );
        assert_eq!(watchdog.tick(start + threshold * 2, Some((2, 1))), None);
        assert_eq!(watchdog.tick(start + threshold * 3, Some((2, 2))), None);
        assert_eq!(watchdog.tick(start + threshold * 4, None), None);
        assert_eq!(watchdog.tick(start + threshold * 20, Some((2, 2))), None);
        assert_eq!(
            watchdog.tick(start + threshold * 21, Some((2, 2))),
            Some(Action::Inspect)
        );
    }

    #[tokio::test]
    async fn native_progress_and_parent_approvals_are_scoped_to_the_child() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let parent_pending = PendingInteractions::default();
        let waits = Arc::new(BlockingWaitState::new());
        let signals = SessionSignalsHandle::new();
        let prompt = Arc::new(Mutex::new(None));
        let control = WorkerControl::Native {
            tx,
            signals: signals.clone(),
            prompt: prompt.clone(),
            waits: waits.clone(),
            pending: Default::default(),
            parent_pending: Some(parent_pending.clone()),
            child_prefix: "subagent:child:".into(),
        };
        assert_eq!(control.runtime_revision(), None);
        *prompt.lock().unwrap() = Some("prompt".into());
        let start = control.runtime_revision().unwrap();
        signals.snapshot().await.unwrap();
        assert_eq!(control.runtime_revision(), Some(start));
        signals.record_worker_activity();
        signals.increment_turn();
        signals.record_tool_call("test");
        signals.update_context_usage(10, 1000);
        signals.update_context_usage(10, 1000);
        assert_eq!(control.runtime_revision(), Some(start + 4));
        let queued = signals.sampling_queued();
        assert_eq!(control.runtime_revision(), None);
        drop(queued);
        assert!(control.runtime_revision().is_some());
        waits.set_depth_for_test(1);
        assert_eq!(control.runtime_revision(), None);
        waits.set_depth_for_test(0);
        parent_pending
            .lock()
            .unwrap()
            .insert("subagent:sibling:question:1".into(), PendingKind::Question);
        assert!(control.runtime_revision().is_some());
        parent_pending.lock().unwrap().insert(
            "subagent:child:permission:1".into(),
            PendingKind::Permission,
        );
        assert_eq!(control.runtime_revision(), None);
    }
}
