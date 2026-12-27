//! Spawn admission: reparenting, duplicate checks, and the admit decision.

use tokio::sync::oneshot;

use super::super::admission::{AdmissionDecision, AdmissionError};
use super::super::coordinator_state::PendingChild;
use super::super::types::{SubagentOwner, SubagentRequest, SubagentResult, SubagentSpawnRequest};
use super::graph::NestedSpawner;
use super::queue::{QueuedCaller, QueuedSpawn, StartOrigin};
use super::{
    ChildRunOutput, ChildRunner, DurableResumeMetadata, LimitedSpawnOrigin, SubagentCoordinator,
    SubagentLimitDecision, SubagentLimitNotice,
};

impl<R: ChildRunner> SubagentCoordinator<R> {
    pub(super) fn handle_spawn(&mut self, command: SubagentSpawnRequest) {
        let SubagentSpawnRequest {
            mut request,
            result_tx,
            mut registered_tx,
        } = command;
        // Registration is a side channel: a background caller still gets its terminal result on
        // `result_tx`. The scheduler actor needs the signal to tell "admitted" from a pre-start
        // reject before it deletes a one-shot.
        let start_ack = if request.run_in_background {
            BackgroundStartAck::OnRegister
        } else {
            BackgroundStartAck::Hold
        };
        if start_ack == BackgroundStartAck::Hold {
            registered_tx = None;
        }
        let spawner = match self.reparent_nested_spawn(&mut request) {
            Ok(spawner) => spawner,
            Err(rejection) => {
                let _ = result_tx.send(rejection);
                return;
            }
        };
        // Late Task spawn after user Stop (detached TaskTool background).
        if self
            .teardown_drains
            .contains_key(&request.parent_session_id)
            || !request.owner.is_workflow()
                && self
                    .spawn_blocked_sessions
                    .contains(&request.parent_session_id)
        {
            let _ = result_tx.send(rejected_spawn_result(
                &request.id,
                "parent session is stopped",
                true,
            ));
            return;
        }
        let id = request.id.clone();
        if self.pending.contains_key(&id)
            || self.active.contains_key(&id)
            || self.completed.contains_key(&id)
            || self.queued.contains_id(&id)
        {
            let _ = result_tx.send(rejected_spawn_result(
                &id,
                &format!("Subagent id '{id}' already exists"),
                false,
            ));
            return;
        }
        let running = self.session_running_count(&request.parent_session_id);
        // Only a registration ack lets the caller return while queued.
        // Native background starts still wait for promotion.
        let waits_in_slot = spawner.is_some() && registered_tx.is_none();
        let admission = self.admission.admit(&request, running, waits_in_slot);
        if waits_in_slot && let AdmissionDecision::Reject(error) = &admission {
            self.notify_limit(
                &request,
                SubagentLimitDecision::RejectedAtConcurrentLimit {
                    limit: self.admission.max_concurrent(),
                },
            );
            let _ = result_tx.send(SubagentResult::failed(id.clone(), id, error.message()));
            return;
        }
        // Root spawns default to depth 1 (preserving explicit overrides such as loop depth 0).
        if spawner.is_none() {
            request.runtime_overrides.spawn_depth.get_or_insert(1);
        }
        self.inherit_resume_metadata(&mut request);
        // Capture spawner identity before `insert_nested` moves `spawner`.
        let spawner_session_id = spawner.as_ref().map(|nested| nested.session_id.clone());
        let spawner_child_id = spawner.as_ref().map(|nested| nested.child_id.clone());
        // The node must exist before any record that can be looked up by `id`, and before
        // reserving a native name (so a missing spawner never squats a task name).
        match spawner {
            Some(spawner) => {
                // Unreachable while reparent only names spawners in `active`.
                if self
                    .graph
                    .insert_nested(&id, &request.parent_session_id, spawner)
                    .is_err()
                {
                    let _ = result_tx.send(rejected_spawn_result(
                        &id,
                        "parent subagent lineage is unknown; refusing to spawn",
                        true,
                    ));
                    return;
                }
            }
            None => self
                .graph
                .insert_root_child(&id, &request.parent_session_id),
        }
        // Native (v2) named agents: validate the name, enforce the per-team
        // cap, and reserve the name before starting or queueing. Roll back the graph node
        // on failure so rejected spawns leave no orphan lineage entry. Skip residency
        // admission/eviction when admission already rejected the spawn so an innocent
        // idle resident worker is never shut down for a rejected child.
        // F-32: Reserve residency ONLY when the spawn is actually starting immediately
        // (queued spawns reserve residency on dequeue in `start_queued_within_capacity`).
        let admit_residency = matches!(admission, AdmissionDecision::Start);
        if let Err(error) =
            self.register_native_spawn(&mut request, spawner_child_id.as_deref(), admit_residency)
        {
            self.graph.remove(&id);
            let _ = result_tx.send(rejected_spawn_result(&id, &error, false));
            return;
        }
        self.groups
            .register(&request, spawner_session_id.as_deref());
        match admission {
            AdmissionDecision::Start => self.start_child(
                *request,
                Some(result_tx),
                registered_tx,
                StartOrigin::Direct,
                None,
                spawner_session_id,
                None,
                None,
            ),
            AdmissionDecision::Enqueue => {
                debug_assert!(
                    !request.owner.is_workflow(),
                    "workflow spawns bypass admission and must never queue"
                );
                tracing::info!(
                    subagent_id = %request.id,
                    parent_session_id = %request.parent_session_id,
                    running,
                    "subagent queued at the concurrent limit"
                );
                self.notify_limit(
                    &request,
                    SubagentLimitDecision::QueuedAtConcurrentLimit {
                        limit: self.admission.max_concurrent(),
                    },
                );
                // Keep `result_tx` so cancel/completion of a queued background
                // child still resolves `spawn()`. Registration is a side channel.
                let deadline = request
                    .awaits_in_foreground()
                    .then(|| tokio::time::Instant::now() + self.config.foreground_budget);
                let agent_address = xai_message_delivery_core::mint_child_address(
                    request.owner.is_workflow(),
                    uuid::Uuid::new_v4().as_u128(),
                );
                self.queued.push_back(QueuedSpawn {
                    request,
                    queued_at: tokio::time::Instant::now(),
                    caller: QueuedCaller::Awaiting {
                        result_tx,
                        deadline,
                    },
                    agent_address,
                    spawner_session_id,
                    wake_origin: None,
                    wake: None,
                });
                // `Hold` already cleared `registered_tx`; fire iff the policy
                // left a signal.
                if let Some(tx) = registered_tx {
                    let _ = tx.send(());
                }
            }
            AdmissionDecision::Reject(error) => {
                self.notify_limit(
                    &request,
                    match &error {
                        AdmissionError::ConcurrentLimitReached { limit } => {
                            SubagentLimitDecision::RejectedAtConcurrentLimit { limit: *limit }
                        }
                    },
                );
                let result = SubagentResult::failed(id.clone(), id, error.message());
                self.finish_never_started(
                    *request,
                    spawner_session_id,
                    Some(result_tx),
                    result,
                    std::time::Instant::now(),
                );
            }
        }
    }

    /// Re-key a nested spawn (its parent is itself a subagent) to the root
    /// session; the spawn graph keeps the ancestors' authority over it.
    fn reparent_nested_spawn(
        &self,
        request: &mut SubagentRequest,
    ) -> Result<Option<NestedSpawner>, SubagentResult> {
        let Some(spawner) = self.active_child_for_session(&request.parent_session_id) else {
            // A late nested call cannot claim to be a new root after its owner retires.
            if self.graph.contains(&request.parent_session_id) {
                return Err(rejected_spawn_result(
                    &request.id,
                    "parent subagent is not active",
                    true,
                ));
            }
            return Ok(None);
        };
        if spawner.cancellation.is_cancelled()
            || self.retiring.contains_key(&spawner.request.id)
            || self.sealing.contains_key(&spawner.request.id)
        {
            // The parent subagent is being torn down, so its late child
            // would be orphaned against the closed scope.
            return Err(rejected_spawn_result(
                &request.id,
                "parent subagent is being torn down",
                true,
            ));
        }
        let root_parent = spawner.request.parent_session_id.clone();
        let spawner_session_id = std::mem::replace(&mut request.parent_session_id, root_parent);
        // The request's flag becomes root-scoped; the spawner's wish lives on the graph node.
        let surface_completion = std::mem::replace(&mut request.surface_completion, false);
        // Nested children keep workflow lineage after reparent so
        // ParentSession Stop does not kill in-flight workflow work.
        if !request.owner.is_workflow()
            && let Some(run_id) = spawner.request.owner.workflow_run_id()
        {
            request.owner = SubagentOwner::workflow(run_id);
        }
        if request.runtime_overrides.loop_task_id.is_none() {
            request.runtime_overrides.loop_task_id =
                spawner.request.runtime_overrides.loop_task_id.clone();
        }
        // Older resume records may have no depth. Keep a known native depth
        // and otherwise fall back to the actual spawner, never the root.
        if request.resume_from.is_none() || request.runtime_overrides.spawn_depth.is_none() {
            let spawner_depth = spawner.request.runtime_overrides.spawn_depth.unwrap_or(1);
            request.runtime_overrides.spawn_depth = Some(spawner_depth.saturating_add(1));
        }
        request
            .runtime_overrides
            .restrict_to(spawner.request.runtime_overrides.ceiling());
        Ok(Some(NestedSpawner {
            child_id: spawner.request.id.clone(),
            session_id: spawner_session_id,
            surface_completion,
        }))
    }

    /// Counts are computed here, not at call sites: a queued spawn counts
    /// itself in `queue_depth` (the notice fires before the push), a rejected
    /// spawn does not.
    pub(super) fn notify_limit(&self, request: &SubagentRequest, decision: SubagentLimitDecision) {
        let Some(sink) = &self.config.limit_sink else {
            return;
        };
        let queued = self.session_queued_count(&request.parent_session_id);
        sink(SubagentLimitNotice {
            parent_session_id: request.parent_session_id.clone(),
            decision,
            running: self.session_running_count(&request.parent_session_id),
            queue_depth: match decision {
                SubagentLimitDecision::QueuedAtConcurrentLimit { .. } => queued + 1,
                SubagentLimitDecision::RejectedAtConcurrentLimit { .. } => queued,
            },
            origin: if request.from_scheduler_loop() {
                LimitedSpawnOrigin::SchedulerLoop
            } else {
                LimitedSpawnOrigin::Task
            },
        });
    }

    /// Route a spawn that never reached the runner through `finish_child`,
    /// so waiters resolve and the id stays queryable; `since` anchors the
    /// record's duration.
    pub(super) fn finish_never_started(
        &mut self,
        mut request: SubagentRequest,
        spawner_session_id: Option<String>,
        spawn_reply: Option<oneshot::Sender<SubagentResult>>,
        result: SubagentResult,
        since: std::time::Instant,
    ) {
        let id = request.id.clone();
        drop(request.spawn_root.take_span());
        self.pending.insert(
            id.clone(),
            PendingChild {
                started_at: since,
                cancellation: request.cancel_token.clone(),
                spawn_reply,
                foreground_deadline: None,
                handle_only: request.run_in_background,
                explicitly_killed: false,
                disposition: Default::default(),
                launched: false,
                attempt_id: xai_message_delivery_core::AttemptId::mint(
                    uuid::Uuid::new_v4().as_u128(),
                ),
                generation: super::ActiveChildGeneration::new(),
                agent_address: None,
                spawner_session_id,
                wake_of: None,
                request,
            },
        );
        self.finish_child(
            &id,
            ChildRunOutput {
                result,
                completion_data: R::CompletionData::default(),
                snapshot_ref: None,
            },
        );
    }

    fn inherit_resume_metadata(&self, request: &mut SubagentRequest) {
        let Some(resume_id) = request
            .resume_from
            .as_deref()
            .filter(|id| xai_tool_types::is_not_sentinel(id))
        else {
            return;
        };
        let source = match self.completed.get(resume_id) {
            Some(child)
                if child.resumable
                    && child.request.parent_session_id == request.parent_session_id =>
            {
                let runtime = &child.request.runtime_overrides;
                DurableResumeMetadata {
                    subagent_type: child.request.subagent_type.clone(),
                    spawn_depth: runtime.spawn_depth,
                    ceiling: runtime.ceiling(),
                }
            }
            Some(_) => return,
            None => {
                let Some(source) = self
                    .runner
                    .durable_resume_metadata(resume_id, &request.parent_session_id)
                else {
                    return;
                };
                source
            }
        };
        request.subagent_type = source.subagent_type;
        if source.spawn_depth.is_some() {
            request.runtime_overrides.spawn_depth = source.spawn_depth;
        }
        request.runtime_overrides.restrict_to(source.ceiling);
    }
}

/// Who should see a registration signal versus the terminal `result_tx` value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BackgroundStartAck {
    /// Fire `registered_tx` once the child is pending or queued.
    OnRegister,
    /// Leave `result_tx` for completion or a foreground-budget handoff.
    Hold,
}

/// A spawn refused before it ever became a child record.
fn rejected_spawn_result(id: &str, error: &str, cancelled: bool) -> SubagentResult {
    if cancelled {
        SubagentResult::cancelled(id, id, error)
    } else {
        SubagentResult::failed(id, id, error)
    }
}
