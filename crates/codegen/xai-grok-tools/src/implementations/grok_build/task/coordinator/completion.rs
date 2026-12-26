//! Between-turn completion buffering: which session is told a child finished.

use super::super::coordinator_state::{
    BufferedCompletion, cap_completion_output, completion_summary,
};
use super::super::types::{SubagentRequest, SubagentResult, SubagentSnapshot};
use super::{ChildRunner, SubagentCoordinator};

/// Sessions unloaded without a `TeardownSession` must not grow the buffer unboundedly.
const MAX_PENDING_COMPLETIONS: usize = 256;

impl<R: ChildRunner> SubagentCoordinator<R> {
    pub(super) fn buffer_completion(
        &mut self,
        request: &SubagentRequest,
        result: &SubagentResult,
        snapshot: &SubagentSnapshot,
    ) {
        if !self.config.buffer_completions {
            return;
        }
        let target = if request.surface_completion {
            // Only direct workflow children skip: nested ones inherit workflow
            // ownership at reparent yet still owe their spawner a reminder.
            if request.owner.is_workflow() {
                return;
            }
            Some(request.parent_session_id.as_str())
        } else {
            self.graph
                .surface_target(&request.id)
                .filter(|spawner| self.is_spawner_live(spawner))
        };
        let Some(parent_session_id) = target else {
            return;
        };
        let mut summary = completion_summary(request, result, snapshot);
        if let Some(cap) = self.config.buffered_completion_output_cap {
            summary.output = cap_completion_output(&summary.output, cap);
        }
        self.pending_completions.push(BufferedCompletion {
            parent_session_id: parent_session_id.to_owned(),
            summary,
        });
        if self.pending_completions.len() > MAX_PENDING_COMPLETIONS {
            let excess = self.pending_completions.len() - MAX_PENDING_COMPLETIONS;
            self.pending_completions.drain(..excess);
        }
    }

    /// A finished spawner has no reader left.
    pub(super) fn purge_completions_for_spawner(&mut self, finished_session: &str) {
        self.pending_completions
            .retain(|completion| completion.parent_session_id != finished_session);
    }

    /// Cancelled counts as gone: nothing will read the buffer.
    fn is_spawner_live(&self, spawner_session_id: &str) -> bool {
        self.active_child_for_session(spawner_session_id)
            .is_some_and(|child| {
                !child.cancellation.is_cancelled() && !self.retiring.contains_key(&child.request.id)
            })
    }
}

use super::GroupWake;
use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct GroupKey {
    parent: String,
    prompt: Option<String>,
    batch: Option<uuid::Uuid>,
    name: String,
}

struct Member {
    id: String,
    order: usize,
    outcome: Option<&'static str>,
    eligible: bool,
}

struct Cohort {
    key: GroupKey,
    members: Vec<Member>,
}

#[derive(Default)]
pub(super) struct Groups {
    calls: HashMap<(String, String), (uuid::Uuid, usize)>,
    open: HashMap<GroupKey, uuid::Uuid>,
    by_worker: HashMap<String, uuid::Uuid>,
    cohorts: HashMap<uuid::Uuid, Cohort>,
}

impl Groups {
    pub(super) fn begin(&mut self, parent: String, batch: uuid::Uuid, calls: Vec<String>) {
        for (order, call) in calls.into_iter().enumerate() {
            self.calls.insert((parent.clone(), call), (batch, order));
        }
    }

    pub(super) fn seal(&mut self, batch: uuid::Uuid) -> Vec<(String, GroupWake)> {
        self.calls.retain(|_, (id, _)| *id != batch);
        let ids: Vec<_> = self
            .open
            .extract_if(|key, _| key.batch == Some(batch))
            .map(|(_, id)| id)
            .collect();
        ids.into_iter().filter_map(|id| self.release(id)).collect()
    }

    pub(super) fn register(&mut self, request: &SubagentRequest, spawner: Option<&str>) {
        let Some(name) = request.runtime_overrides.group.clone() else {
            return;
        };
        let parent = spawner.unwrap_or(&request.parent_session_id).to_owned();
        let slot = request
            .tool_call_id
            .as_ref()
            .and_then(|call| self.calls.get(&(parent.clone(), call.clone())).copied());
        let key = GroupKey {
            parent,
            prompt: request.parent_prompt_id.clone(),
            batch: slot.map(|s| s.0),
            name,
        };
        let id = *self
            .open
            .entry(key.clone())
            .or_insert_with(uuid::Uuid::now_v7);
        self.by_worker.insert(request.id.clone(), id);
        let cohort = self.cohorts.entry(id).or_insert_with(|| Cohort {
            key,
            members: Vec::new(),
        });
        let order = slot.map_or(cohort.members.len(), |s| s.1);
        cohort.members.push(Member {
            id: request.id.clone(),
            order,
            outcome: None,
            eligible: false,
        });
    }

    pub(super) fn suppress(&mut self, worker: &str) {
        if let Some(cohort) = self
            .by_worker
            .get(worker)
            .and_then(|id| self.cohorts.get_mut(id))
            && let Some(member) = cohort.members.iter_mut().find(|m| m.id == worker)
        {
            member.eligible = false;
        }
    }

    pub(super) fn settle(
        &mut self,
        request: &SubagentRequest,
        result: &SubagentResult,
        eligible: bool,
    ) -> Option<(String, GroupWake)> {
        let id = *self.by_worker.get(&request.id)?;
        let cohort = self.cohorts.get_mut(&id)?;
        let member = cohort.members.iter_mut().find(|m| m.id == request.id)?;
        if member.outcome.is_some() {
            return None;
        }
        member.outcome = Some(result.status());
        member.eligible = eligible;

        // A direct API caller has no shell batch guard. Its first terminal receipt
        // closes the cohort so a later launch can never reopen a settled group.
        if cohort.key.batch.is_none() && self.open.get(&cohort.key) == Some(&id) {
            self.open.remove(&cohort.key);
        }
        self.release(id)
    }

    fn release(&mut self, id: uuid::Uuid) -> Option<(String, GroupWake)> {
        let cohort = self.cohorts.get(&id)?;
        if self.open.get(&cohort.key) == Some(&id)
            || cohort.members.iter().any(|m| m.outcome.is_none())
        {
            return None;
        }
        let mut cohort = self.cohorts.remove(&id)?;
        cohort.members.sort_by_key(|member| member.order);
        let mut summary = format!("Worker group {} settled.", cohort.key.name);
        let mut member_ids = Vec::new();
        for member in cohort.members {
            if self.by_worker.get(&member.id) == Some(&id) {
                self.by_worker.remove(&member.id);
            }
            if member.eligible {
                summary.push_str(&format!(
                    "\n{} ({})",
                    member.id,
                    member.outcome.unwrap_or("indeterminate")
                ));
                member_ids.push(member.id);
            }
        }
        if member_ids.is_empty() {
            return None;
        }
        let limit = super::super::super::task_output::WORKER_RESPONSE_BYTES;
        let (summary, overflow) = if summary.len() > limit {
            let preview = crate::util::truncate::truncate_str(&summary, limit).to_owned();
            (preview, Some(summary))
        } else {
            (summary, None)
        };
        Some((
            cohort.key.parent,
            GroupWake {
                cohort_id: id.to_string(),
                summary,
                overflow,
                member_ids,
            },
        ))
    }
}
