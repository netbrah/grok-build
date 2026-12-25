//! Session-bound worker controls. The actor owns both observation and waiter registration.
use futures::FutureExt;
use tokio::sync::oneshot;
use xai_tool_types::{WaitForAction, WaitForScope, WaitForToolInput, worker_wait_ms};

use super::super::coordinator_state::{
    WaitReply, running_inspection, running_seed, terminal_snapshot,
};
use super::super::types::{SubagentResult, SubagentSnapshot, WorkerControlOutcome};
use super::{ChildControl, ChildRunner, SubagentCancelOutcome, SubagentCoordinator};

impl<R: ChildRunner> SubagentCoordinator<R> {
    pub(super) fn immediate_snapshot(&self, id: &str) -> Option<SubagentSnapshot> {
        if let Some(child) = self.active.get(id) {
            if child.request.owner.is_workflow() {
                return None;
            }
            // A busy child must not extend a wait's deadline or block a status request.
            let progress = child.control.progress().now_or_never().unwrap_or_default();
            return Some(running_inspection(running_seed(child), progress).snapshot);
        }
        self.ready_snapshot(id)
    }

    pub(super) fn worker_visible(&self, id: &str, parent: Option<&str>) -> bool {
        if parent == Some(id) || !self.is_reachable_from_session(id, parent) {
            return false;
        }
        self.active
            .get(id)
            .map(|c| &c.request)
            .or_else(|| self.pending.get(id).map(|c| &c.request))
            .or_else(|| self.completed.get(id).map(|c| &c.request))
            .or_else(|| {
                self.queued
                    .iter()
                    .find(|q| q.request.id == id)
                    .map(|q| q.request.as_ref())
            })
            .is_some_and(|request| !request.owner.is_workflow())
    }

    pub(super) fn observe_worker(
        &mut self,
        id: &str,
        parent: Option<&str>,
        timeout_ms: Option<u64>,
        reply: WaitReply,
    ) {
        if !self.worker_visible(id, parent) {
            reply.send(None);
            return;
        }
        let is_abandoned = self.retiring.get(id).is_some_and(|state| state.abandoned);
        if is_abandoned
            || self
                .completed
                .get(id)
                .is_some_and(|child| child.result.is_indeterminate())
                && matches!(&reply, WaitReply::Control(_))
        {
            let snapshot = if is_abandoned {
                self.active
                    .get(id)
                    .map(|c| &c.request)
                    .or_else(|| self.pending.get(id).map(|c| &c.request))
                    .filter(|request| !request.owner.is_workflow())
                    .map(|request| {
                        let outcome = SubagentResult::indeterminate(
                            id,
                            id,
                            "Worker ownership lost before a confirmed exit.",
                        );
                        terminal_snapshot(request, &outcome, None, None, 0)
                    })
                    .or_else(|| self.ready_snapshot(id))
            } else {
                self.ready_snapshot(id)
            };
            reply.abandon(snapshot);
            return;
        }
        if let Some(timeout) = timeout_ms {
            self.waiters
                .entry(id.to_owned())
                .or_default()
                .push(super::BlockingWaiter {
                    deadline: tokio::time::Instant::now()
                        + std::time::Duration::from_millis(timeout),
                    respond_to: reply,
                });
            // Recheck after registration, before allowing another actor turn.
            if let Some(child) = self.completed.get(id) {
                let snapshot = self.completed_snapshot_for_query(child);
                for waiter in self.waiters.remove(id).unwrap_or_default() {
                    if waiter.respond_to.send(Some(snapshot.clone())) {
                        self.groups.suppress(id);
                    }
                }
            }
        } else if reply.send(self.immediate_snapshot(id)) && self.completed.contains_key(id) {
            self.groups.suppress(id);
        }
    }

    pub(super) fn handle_wait_for(
        &mut self,
        parent: String,
        input: WaitForToolInput,
        respond_to: oneshot::Sender<WorkerControlOutcome>,
    ) {
        use WorkerControlOutcome as Outcome;
        let id = input.target.trim();
        if !self.worker_visible(id, Some(&parent))
            || (input.scope == WaitForScope::Children
                && self
                    .graph
                    .direct_spawner(id)
                    .or_else(|| self.graph.root_session(id))
                    != Some(parent.as_str()))
        {
            let _ = respond_to.send(Outcome::NotFound);
            return;
        }

        let outcome = match input.action {
            WaitForAction::Wait | WaitForAction::Status => {
                let timeout =
                    (input.action == WaitForAction::Wait).then(|| worker_wait_ms(input.timeout_ms));
                self.observe_worker(id, Some(&parent), timeout, WaitReply::Control(respond_to));
                return;
            }
            WaitForAction::Interrupt => {
                if self.active.get(id).is_some_and(|child| {
                    !self.retiring.contains_key(id)
                        && !self.sealing.contains_key(id)
                        && !child.cancellation.is_cancelled()
                        && child.control.interrupt()
                }) {
                    Outcome::Interrupted
                } else {
                    Outcome::Unsupported
                }
            }
            WaitForAction::Kill => match self.cancel_one(id, Some(&parent), true) {
                SubagentCancelOutcome::Cancelled => Outcome::Pending,
                SubagentCancelOutcome::AlreadyFinished { .. } => self
                    .ready_snapshot(id)
                    .map_or(Outcome::NotFound, Outcome::Snapshot),
                SubagentCancelOutcome::NotFound => Outcome::NotFound,
                SubagentCancelOutcome::Abandoned => Outcome::Abandoned,
            },
        };
        let consumed =
            matches!(&outcome, Outcome::Snapshot(snapshot) if snapshot.status.is_terminal());
        if respond_to.send(outcome).is_ok() && consumed {
            self.groups.suppress(id);
        }
    }
}
