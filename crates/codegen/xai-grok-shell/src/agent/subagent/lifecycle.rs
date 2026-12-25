//! Parent-side worker observations. One handle is shared by the admission
//! owner, runtime control and completion callback for exactly one attempt.

use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use tokio::sync::{mpsc, oneshot};
use tokio_util::{sync::CancellationToken, task::AbortOnDropHandle};
use xai_grok_hooks::event::{HookPayload, TaskIdentity, TaskUsage};
use xai_grok_mods::ModChildControl;

use super::admission::SubagentContract;
use super::stall_watchdog::{WorkerControl, WorkerStallWatchdog};
use super::time_limit::{TimeEvent, WorkerClock};
use super::{ShellCompletionData, SubagentResult};
use crate::session::pending_interaction::PendingInteractions;
use crate::session::{SessionCommand, SessionHandle};

type Parent = mpsc::UnboundedSender<SessionCommand>;
const OBSERVER_ACK_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Clone)]
pub(super) struct WorkerLifecycle(Arc<Attempt>);

struct Attempt {
    task: TaskIdentity,
    parent: Option<Parent>,
    cancellation: CancellationToken,
    stopped: CancellationToken,
    clock: Option<WorkerClock>,
    state: Mutex<State>,
}

impl Drop for Attempt {
    fn drop(&mut self) {
        self.stopped.cancel();
    }
}

#[derive(Default, PartialEq)]
enum Phase {
    #[default]
    Busy,
    Draining,
    Idle,
    Completed {
        receipt: String,
        observed: bool,
    },
}

#[derive(Default)]
struct State {
    phase: Phase,
    idle_epoch: u64,
    revision: u64,
    control: Option<WorkerControl>,
    remaining_at_finish: Option<u64>,
    time_limit_reminded: bool,
}

fn send(parent: &Parent, payload: HookPayload, observed: Option<oneshot::Sender<()>>) -> bool {
    parent
        .send(SessionCommand::WorkerLifecycle {
            payload: Box::new(payload),
            observed,
        })
        .is_ok()
}

impl WorkerLifecycle {
    fn start(
        task: TaskIdentity,
        parent: Option<Parent>,
        cancellation: CancellationToken,
        clock: Option<WorkerClock>,
    ) -> (Self, Option<oneshot::Receiver<()>>) {
        let worker = Self(Arc::new(Attempt {
            task,
            parent,
            stopped: cancellation.child_token(),
            cancellation,
            clock,
            state: Mutex::new(State {
                time_limit_reminded: clock.is_some_and(WorkerClock::initially_reminded),
                ..State::default()
            }),
        }));
        let observed = worker.0.parent.as_ref().and_then(|parent| {
            let (tx, rx) = oneshot::channel();
            send(
                parent,
                HookPayload::TaskCreated {
                    task: worker.0.task.clone(),
                    delivery_id: format!("{}:created", worker.0.task.attempt_id),
                },
                Some(tx),
            )
            .then_some(rx)
        });
        if let Some(clock) = clock {
            // A sleeping deadline must never keep the attempt or actor alive.
            let weak = Arc::downgrade(&worker.0);
            clock.arm(worker.0.stopped.clone(), move |event| {
                if let Some(attempt) = weak.upgrade() {
                    attempt.on_time_event(event);
                }
            });
        }
        (worker, observed)
    }

    pub(super) fn stopped(&self) -> CancellationToken {
        self.0.stopped.clone()
    }

    pub(super) fn revision(&self) -> Option<u64> {
        let state = self.0.state.lock();
        (state.phase == Phase::Busy && !self.0.stopped.is_cancelled()).then_some(state.revision)
    }

    pub(super) fn work(&self) {
        let mut state = self.0.state.lock();
        if self.0.stopped.is_cancelled() {
            return;
        }
        if matches!(state.phase, Phase::Idle | Phase::Draining) {
            state.phase = Phase::Busy;
        }
        state.revision = state.revision.wrapping_add(1);
    }

    fn draining(&self) {
        let mut state = self.0.state.lock();
        if state.phase == Phase::Busy {
            state.phase = Phase::Draining;
        }
    }

    fn idle(&self) {
        let mut state = self.0.state.lock();
        if self.0.stopped.is_cancelled() || !matches!(state.phase, Phase::Busy | Phase::Draining) {
            return;
        }
        state.phase = Phase::Idle;
        state.idle_epoch += 1;
        if let Some(parent) = &self.0.parent {
            send(
                parent,
                HookPayload::TeammateIdle {
                    task: self.0.task.clone(),
                    delivery_id: format!("{}:idle:{}", self.0.task.attempt_id, state.idle_epoch),
                    idle_epoch: state.idle_epoch,
                },
                None,
            );
        }
    }

    fn finish(&self) {
        self.stop_clock(&mut self.0.state.lock());
    }

    fn stop_clock(&self, state: &mut State) {
        if state.remaining_at_finish.is_none() {
            state.remaining_at_finish = self.0.clock.map(WorkerClock::remaining_ms);
        }
        self.0.stopped.cancel();
        state.control = None;
    }

    async fn completed(
        &self,
        result: &SubagentResult,
        rank: u8,
        receipt_id: &str,
        output_ref: Option<String>,
    ) -> bool {
        {
            let mut state = self.0.state.lock();
            if let Phase::Completed { receipt, observed } = &state.phase {
                if receipt != receipt_id || *observed {
                    return receipt == receipt_id;
                }
            } else {
                self.stop_clock(&mut state);
                state.phase = Phase::Completed {
                    receipt: receipt_id.to_owned(),
                    observed: false,
                };
            }
        }
        let Some(parent) = &self.0.parent else {
            return false;
        };
        // The actor deduplicates a retry by receipt even when its first
        // acknowledgement was lost. Never wait with the lifecycle lock held.
        let acknowledged = send_completed(
            parent,
            self.0.task.clone(),
            result,
            rank,
            receipt_id,
            output_ref,
        )
        .await;
        if acknowledged && let Phase::Completed { observed, .. } = &mut self.0.state.lock().phase {
            *observed = true;
        }
        acknowledged
    }

    fn monitor(&self, control: WorkerControl, default_secs: u64) -> Option<AbortOnDropHandle<()>> {
        if self.0.clock.is_some() {
            self.0.state.lock().control = Some(control.clone());
        }
        WorkerStallWatchdog::spawn(self.clone(), control, default_secs)
    }

    pub(super) fn cancel_if_stalled(&self, revision: u64) {
        let state = self.0.state.lock();
        if state.phase == Phase::Busy
            && state.revision == revision
            && !self.0.stopped.is_cancelled()
        {
            self.0.cancellation.cancel();
        }
    }
}

impl Attempt {
    fn on_time_event(&self, event: TimeEvent) {
        let mut state = self.state.lock();
        if self.stopped.is_cancelled() {
            return;
        }
        match event {
            TimeEvent::Expired => self.cancellation.cancel(),
            TimeEvent::Reminder { deadline } => {
                if state.phase != Phase::Busy || deadline <= tokio::time::Instant::now() {
                    return;
                }
                state.time_limit_reminded = true;
                let reminder = || SessionCommand::WorkerTimeReminder {
                    subagent_id: self.task.subagent_id.clone(),
                    deadline,
                    stopped: self.stopped.clone(),
                };
                if let Some(control) = &state.control
                    && control.remind(&self.task.attempt_id, deadline, reminder())
                {
                    return;
                }
                // Bootstrap and sidecars without live steering can still
                // notify their parent of the approaching deadline.
                if let Some(parent) = &self.parent {
                    let _ = parent.send(reminder());
                }
            }
        }
    }
}

fn identity(contract: &SubagentContract) -> TaskIdentity {
    TaskIdentity {
        parent_session_id: contract.parent.clone(),
        spawner_session_id: contract.spawner.clone(),
        subagent_id: contract.child.clone(),
        attempt_id: contract.attempt.clone(),
        tier: contract.tier,
        subagent_type: contract.subagent_type.clone(),
        group: contract.group.clone(),
    }
}

impl ShellCompletionData {
    pub(super) async fn admitted(
        &self,
        cancellation: CancellationToken,
        remaining_ms: Option<u64>,
    ) {
        self.admitted_with_reminder(cancellation, remaining_ms, false)
            .await;
    }

    pub(super) async fn admitted_with_reminder(
        &self,
        cancellation: CancellationToken,
        remaining_ms: Option<u64>,
        already_reminded: bool,
    ) {
        let (task, clock) = {
            let state = self.state.lock();
            let Some(accepted) = &state.admission else {
                return;
            };
            let contract = &accepted.contract;
            (
                identity(contract),
                WorkerClock::new_with_reminded(
                    contract.time_limit_ms,
                    remaining_ms,
                    already_reminded,
                ),
            )
        };
        self.start_observers(task, cancellation, clock).await;
    }

    async fn start_observers(
        &self,
        task: TaskIdentity,
        cancellation: CancellationToken,
        clock: Option<WorkerClock>,
    ) {
        let (stopped, observed) = {
            let mut state = self.state.lock();
            if state.lifecycle.is_some() {
                return;
            }
            let (worker, observed) =
                WorkerLifecycle::start(task, self.parent_cmd_tx.clone(), cancellation, clock);
            let stopped = worker.stopped();
            state.lifecycle = Some(worker);
            (stopped, observed)
        };
        // Wait for parent dispatch only. Observer commands run independently
        // and cannot veto admission or keep a cancelled worker alive.
        if let Some(observed) = observed {
            tokio::select! {
                _ = stopped.cancelled() => {}
                _ = tokio::time::timeout(OBSERVER_ACK_TIMEOUT, observed) => {}
            }
        }
    }

    pub(super) fn worker_lifecycle(&self) -> Option<WorkerLifecycle> {
        self.state.lock().lifecycle.clone()
    }

    pub(super) fn remaining_ms(&self) -> Option<u64> {
        let worker = self.worker_lifecycle()?;
        worker
            .0
            .state
            .lock()
            .remaining_at_finish
            .or_else(|| worker.0.clock.map(WorkerClock::remaining_ms))
    }

    pub(super) fn time_limit_reminded(&self) -> bool {
        self.worker_lifecycle()
            .is_some_and(|worker| worker.0.state.lock().time_limit_reminded)
    }

    pub(super) fn monitor_native(
        &self,
        child: &SessionHandle,
        parent_pending: Option<PendingInteractions>,
        default_secs: u64,
    ) -> Option<AbortOnDropHandle<()>> {
        self.worker_lifecycle()?
            .monitor(WorkerControl::native(child, parent_pending), default_secs)
    }

    pub(super) fn monitor_mod(
        &self,
        control: ModChildControl,
        default_secs: u64,
    ) -> Option<AbortOnDropHandle<()>> {
        self.worker_lifecycle()?
            .monitor(WorkerControl::Mod(control), default_secs)
    }

    pub(super) fn worker_draining(&self) {
        if let Some(worker) = self.worker_lifecycle() {
            worker.draining();
        }
    }

    pub(super) fn worker_idle(&self) {
        if let Some(worker) = self.worker_lifecycle() {
            worker.idle();
        }
    }

    pub(super) fn worker_finished(&self) {
        if let Some(worker) = self.worker_lifecycle() {
            worker.finish();
        }
    }

    pub(super) async fn task_completed(
        &self,
        result: &SubagentResult,
        rank: u8,
        receipt_id: &str,
        output_ref: Option<String>,
    ) -> bool {
        let Some(worker) = self.worker_lifecycle() else {
            return false;
        };
        worker.completed(result, rank, receipt_id, output_ref).await
    }
}

async fn send_completed(
    tx: &Parent,
    task: TaskIdentity,
    result: &SubagentResult,
    rank: u8,
    receipt_id: &str,
    output_ref: Option<String>,
) -> bool {
    let outcome = match rank {
        0 => "completed",
        1 => "failed",
        2 => "cancelled",
        3 => "abandoned",
        _ => return false,
    };
    let (ack, observed) = oneshot::channel();
    send(
        tx,
        HookPayload::TaskCompleted {
            task,
            delivery_id: receipt_id.to_owned(),
            outcome: outcome.into(),
            rank,
            usage: TaskUsage {
                turns: result.turns,
                tool_calls: result.tool_calls,
                tokens_used: result.tokens_used,
                output_tokens_used: result.output_tokens_used,
                total_tokens_used: result.total_tokens_used,
                output_usage_incomplete: result.output_usage_incomplete,
                duration_ms: result.duration_ms,
            },
            output_ref: output_ref.filter(|r| !r.is_empty() && r.len() <= 2048),
        },
        Some(ack),
    ) && matches!(
        tokio::time::timeout(OBSERVER_ACK_TIMEOUT, observed).await,
        Ok(Ok(()))
    )
}

pub(super) async fn replay_completed(
    tx: &Parent,
    contract: &SubagentContract,
    result: &SubagentResult,
    rank: u8,
    receipt_id: &str,
    output_ref: Option<String>,
) -> bool {
    send_completed(tx, identity(contract), result, rank, receipt_id, output_ref).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task_identity() -> TaskIdentity {
        TaskIdentity {
            parent_session_id: "parent".into(),
            spawner_session_id: "spawner".into(),
            subagent_id: "child".into(),
            attempt_id: "attempt".into(),
            tier: 1,
            subagent_type: "explore".into(),
            group: Some("review".into()),
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn worker_observers_follow_admission_idle_epochs_and_one_terminal_receipt() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let data = ShellCompletionData {
            parent_cmd_tx: Some(tx),
            attempt_id: Some(xai_message_delivery_core::AttemptId::mint(41)),
            ..Default::default()
        };
        let cancel = CancellationToken::new();
        data.admitted(cancel.clone(), None).await;
        assert!(data.worker_lifecycle().is_none());
        assert!(rx.try_recv().is_err());
        let admit = data.start_observers(task_identity(), cancel.clone(), None);
        tokio::pin!(admit);
        assert!(matches!(
            futures::poll!(&mut admit),
            std::task::Poll::Pending
        ));
        let SessionCommand::WorkerLifecycle {
            payload,
            observed: Some(ack),
        } = rx.try_recv().unwrap()
        else {
            panic!("missing created event");
        };
        let HookPayload::TaskCreated { task, .. } = *payload else {
            panic!("expected TaskCreated");
        };
        assert_eq!(task.parent_session_id, "parent");
        assert_eq!(task.spawner_session_id, "spawner");
        assert_eq!(task.tier, 1);
        assert_eq!(task.group.as_deref(), Some("review"));
        ack.send(()).unwrap();
        admit.await;
        data.start_observers(task_identity(), cancel.clone(), None)
            .await;
        assert!(rx.try_recv().is_err());
        let worker = data.worker_lifecycle().unwrap();
        assert!(worker.revision().is_some());
        data.worker_draining();
        assert!(worker.revision().is_none());
        worker.work();
        assert!(worker.revision().is_some());
        data.worker_draining();
        assert!(worker.revision().is_none());
        for epoch in 1..=2 {
            if epoch == 2 {
                worker.work();
            }
            data.worker_idle();
            data.worker_idle();
            let SessionCommand::WorkerLifecycle { payload, .. } = rx.try_recv().unwrap() else {
                panic!("missing idle event");
            };
            let HookPayload::TeammateIdle {
                idle_epoch,
                delivery_id,
                ..
            } = *payload
            else {
                panic!("expected TeammateIdle");
            };
            assert_eq!(idle_epoch, epoch);
            assert_eq!(delivery_id, format!("{}:idle:{epoch}", task.attempt_id));
            assert!(rx.try_recv().is_err());
        }
        data.worker_finished();
        let result = SubagentResult {
            total_tokens_used: 15,
            output: "full output must stay private".into(),
            ..Default::default()
        };
        let completion = data.task_completed(&result, 2, "receipt", Some("spill-id".into()));
        tokio::pin!(completion);
        assert!(futures::poll!(&mut completion).is_pending());
        let SessionCommand::WorkerLifecycle {
            payload,
            observed: Some(ack),
        } = rx.try_recv().unwrap()
        else {
            panic!("missing terminal event");
        };
        let value = serde_json::to_value(payload).unwrap();
        assert_eq!(value["deliveryId"], "receipt");
        assert_eq!(value["outcome"], "cancelled");
        assert_eq!(value["usage"]["totalTokensUsed"], 15);
        assert_eq!(value["outputRef"], "spill-id");
        assert!(value.get("output").is_none());
        drop(ack);
        assert!(!completion.await);
        assert!(!data.task_completed(&result, 3, "stale", None).await);
        let retry = data.task_completed(&result, 2, "receipt", Some("spill-id".into()));
        tokio::pin!(retry);
        assert!(futures::poll!(&mut retry).is_pending());
        let SessionCommand::WorkerLifecycle {
            payload,
            observed: Some(ack),
        } = rx.try_recv().unwrap()
        else {
            panic!("lost delivery must remain replayable");
        };
        assert_eq!(serde_json::to_value(payload).unwrap(), value);
        ack.send(()).unwrap();
        assert!(retry.await);
        assert!(data.task_completed(&result, 2, "receipt", None).await);
        worker.work();
        data.worker_idle();
        assert!(rx.try_recv().is_err());
        assert!(!cancel.is_cancelled());
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_sidecar_receives_one_interrupt_before_attempt_cancellation() {
        use xai_grok_mods::HostFrame;

        let cancel = CancellationToken::new();
        let (worker, _) = WorkerLifecycle::start(task_identity(), None, cancel.clone(), None);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let control = ModChildControl::new(
            tx,
            Default::default(),
            Default::default(),
            true,
            CancellationToken::new(),
            Default::default(),
        );
        let threshold = Duration::from_secs(1);
        let monitor = tokio::spawn(WorkerStallWatchdog::run(
            worker.clone(),
            WorkerControl::Mod(control),
            threshold,
        ));
        let tick = || async {
            tokio::time::advance(threshold).await;
            tokio::task::yield_now().await;
        };
        tokio::task::yield_now().await;
        tick().await; // inspect
        worker.work();
        tick().await; // progress clears the escalation
        worker.draining();
        tick().await;
        worker.idle();
        tick().await;
        worker.work();
        tick().await; // new busy period
        tick().await; // inspect
        assert!(rx.try_recv().is_err());
        tick().await;
        assert!(matches!(rx.try_recv(), Ok(HostFrame::Interrupt)));
        assert!(!cancel.is_cancelled());
        tick().await;
        assert!(cancel.is_cancelled());
        assert!(rx.try_recv().is_err());
        monitor.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn time_limit_steers_live_sidecar_once_then_expires() {
        use xai_grok_mods::{HostFrame, MessageMode};

        let cancel = CancellationToken::new();
        let (worker, _) = WorkerLifecycle::start(
            task_identity(),
            None,
            cancel.clone(),
            WorkerClock::new(Some(1000), None),
        );
        let (tx, mut rx) = mpsc::unbounded_channel();
        let pending = Arc::new(Mutex::new(std::collections::HashSet::new()));
        let control = ModChildControl::new(
            tx,
            pending.clone(),
            Default::default(),
            true,
            CancellationToken::new(),
            Default::default(),
        );
        let _monitor = worker.monitor(WorkerControl::Mod(control), 0);
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_millis(750)).await;
        tokio::task::yield_now().await;
        let HostFrame::Message {
            message_id,
            mode: MessageMode::Steer,
            text,
            ..
        } = rx.try_recv().unwrap()
        else {
            panic!("missing steer")
        };
        assert!(pending.lock().remove(&message_id));
        assert!(text.contains("250 ms"));
        assert!(!cancel.is_cancelled());
        tokio::time::advance(Duration::from_millis(250)).await;
        tokio::task::yield_now().await;
        assert!(cancel.is_cancelled());
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn worker_time_limit_covers_bootstrap_and_freezes_during_terminal_storage() {
        for finish in [false, true] {
            let data = ShellCompletionData {
                attempt_id: Some(xai_message_delivery_core::AttemptId::mint(42)),
                ..Default::default()
            };
            let cancel = CancellationToken::new();
            data.start_observers(
                task_identity(),
                cancel.clone(),
                WorkerClock::new(Some(1000), Some(600)),
            )
            .await;
            tokio::time::advance(Duration::from_millis(300)).await;
            assert_eq!(data.remaining_ms(), Some(300));
            if finish {
                data.worker_finished();
            }
            tokio::time::advance(Duration::from_millis(400)).await;
            tokio::task::yield_now().await;
            assert_eq!(cancel.is_cancelled(), !finish);
            assert_eq!(data.remaining_ms(), Some(if finish { 300 } else { 0 }));
        }
    }
}
