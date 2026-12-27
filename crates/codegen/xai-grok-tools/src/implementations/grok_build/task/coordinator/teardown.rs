//! Cancellation is a fence followed by leaf-first signalling, never a forced removal.
//! A bounded drain can stop waiting. Only worker exit releases the underlying ownership.
use super::super::coordinator_state::terminal_snapshot;
use super::super::types::WorkerControlOutcome;
use super::*;
use tokio::time::Instant;

pub(super) struct Retiring {
    pub(super) deadline: Instant,
    signalled: bool,
    pub(super) abandoned: bool,
}

impl<R: ChildRunner> SubagentCoordinator<R> {
    pub(super) fn retire(
        &mut self,
        matches: impl Fn(&SubagentRequest) -> bool,
        explicit: bool,
        session_gone: bool,
        include_descendants: bool,
    ) {
        let deadline = Instant::now() + TEARDOWN_DRAIN_MAX;
        let roots: Vec<_> = self
            .active
            .values()
            .filter(|c| matches(&c.request))
            .map(|c| c.child_session_id.clone())
            .chain(
                self.completed
                    .values()
                    .filter(|c| matches(&c.request))
                    .map(|c| c.child_session_id.clone()),
            )
            .chain(
                self.pending
                    .values()
                    .filter(|c| matches(&c.request))
                    .flat_map(|c| {
                        let displaced = c
                            .wake_of
                            .as_ref()
                            .map(|d| d.completed.child_session_id.clone())
                            .filter(|sid| sid != &c.request.id);
                        std::iter::once(c.request.id.clone()).chain(displaced)
                    }),
            )
            .collect();
        let selected = |r: &SubagentRequest| {
            matches(r)
                || (include_descendants
                    && !r.owner.is_workflow()
                    && roots
                        .iter()
                        .any(|ancestor| self.graph.is_ancestor(&r.id, ancestor)))
        };
        let ids: HashSet<String> = self
            .active
            .values()
            .map(|c| &c.request)
            .chain(self.pending.values().map(|c| &c.request))
            .chain(self.queued.iter().map(|q| q.request.as_ref()))
            .filter(|request| selected(request))
            .map(|request| request.id.clone())
            .collect();
        let mut completed = Vec::new();
        for child in self.completed.values_mut().filter(|c| selected(&c.request)) {
            child.wake_eligible = false;
            completed.push(child.request.id.clone());
        }
        for id in completed {
            self.groups.suppress(&id);
            self.reject_pending_wakes_for_id(&id);
        }
        // Fence every generation before a queued cancellation can release a slot.
        for id in &ids {
            if let Some(c) = self.active.get_mut(id) {
                c.explicitly_killed |= explicit;
                c.disposition.cancel();
                if session_gone {
                    c.request.surface_completion = false;
                    c.disposition = PendingDisposition::TornDown;
                }
            }
            if let Some(c) = self.pending.get_mut(id) {
                c.explicitly_killed |= explicit;
                c.disposition.cancel();
                if session_gone {
                    c.request.surface_completion = false;
                    c.disposition = PendingDisposition::TornDown;
                }
            }
            self.retiring.entry(id.clone()).or_insert(Retiring {
                deadline,
                signalled: false,
                abandoned: false,
            });
        }
        if session_gone {
            for queued in self
                .queued
                .iter_mut()
                .filter(|q| ids.contains(&q.request.id))
            {
                queued.request.surface_completion = false;
            }
        }
        self.remove_queued(|q| ids.contains(&q.id));
        self.retiring
            .retain(|id, _| self.pending.contains_key(id) || self.active.contains_key(id));
        self.advance_retirement();
    }

    fn leaf_order(&self, ids: impl Iterator<Item = String>) -> Vec<String> {
        let mut ids = ids.collect::<Vec<_>>();
        ids.sort_by(|a, b| self.graph.depth(b).cmp(&self.graph.depth(a)).then(a.cmp(b)));
        ids
    }

    fn signal(&mut self, id: &str) {
        self.reject_spawn_ready_ids(&[id.to_owned()]);
        if let Some(c) = self.pending.get(id) {
            c.cancellation.cancel();
        } else if let Some(c) = self.active.get(id) {
            c.cancellation.cancel();
            // A panicking runtime must not prevent signalling the remaining owners.
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| c.control.cancel()))
                .is_err()
            {
                tracing::error!(subagent_id = id, "worker cancellation panicked");
            }
        }
    }

    pub(super) fn advance_retirement(&mut self) {
        let ids = self.leaf_order(
            self.retiring
                .iter()
                .filter(|(_, state)| !state.signalled)
                .map(|(id, _)| id.clone()),
        );
        for id in ids {
            let session = self
                .active
                .get(&id)
                .map(|c| c.child_session_id.as_str())
                .or_else(|| {
                    self.pending
                        .get(&id)
                        .and_then(|c| c.wake_of.as_ref())
                        .map(|d| d.completed.child_session_id.as_str())
                })
                .unwrap_or(id.as_str());
            if self
                .retiring
                .iter()
                .any(|(other, state)| {
                    !state.abandoned
                        && (self.graph.is_ancestor(other, session)
                            || self.graph.is_ancestor(other, &id))
                })
            {
                continue;
            }
            if let Some(state) = self.retiring.get_mut(&id) {
                state.signalled = true;
            }
            if !self.sealing.contains_key(&id) {
                self.signal(&id);
            }
        }
    }

    fn abandon(&mut self, id: &str) {
        if self.retiring.get(id).is_some_and(|state| state.abandoned) {
            return;
        }
        let signalled = self.retiring.get(id).is_some_and(|state| state.signalled);
        if let Some(state) = self.retiring.get_mut(id) {
            state.abandoned = true;
            state.signalled = true;
        }
        if !signalled {
            self.signal(id);
        }
        let (request, attempt, reply) = if let Some(c) = self.active.get_mut(id) {
            c.disposition = PendingDisposition::TornDown;
            c.request.surface_completion = false;
            c.handle_only = true;
            c.foreground_deadline = None;
            (&c.request, &c.attempt_id, c.spawn_reply.take())
        } else if let Some(c) = self.pending.get_mut(id) {
            c.disposition = PendingDisposition::TornDown;
            c.request.surface_completion = false;
            c.handle_only = true;
            c.foreground_deadline = None;
            (&c.request, &c.attempt_id, c.spawn_reply.take())
        } else {
            return;
        };
        if let Some(prompt) = &request.parent_prompt_id {
            self.usage_not_applied_prompts.insert(PromptScope::new(
                request.parent_session_id.clone(),
                prompt.clone(),
            ));
        }
        let outcome =
            SubagentResult::indeterminate(id, id, "Worker ownership lost before a confirmed exit.");
        let snapshot = terminal_snapshot(request, &outcome, None, None, 0);
        if let Some(tx) = reply {
            let _ = tx.send(outcome);
        }
        for waiter in self.waiters.remove(id).unwrap_or_default() {
            waiter.respond_to.abandon(Some(snapshot.clone()));
        }
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.runner.on_abandoned(request, attempt)
        }))
        .is_err()
        {
            tracing::error!(subagent_id = id, "abandonment enqueue panicked");
        }
        if request.owner.is_workflow() {
            self.resolve_workflow_cancel_waiters(id, true);
        }
    }

    pub(super) fn expire_retirements(&mut self, now: Instant) {
        let overdue = self.leaf_order(
            self.retiring
                .iter()
                .filter(|(_, state)| !state.abandoned && state.deadline <= now)
                .map(|(id, _)| id.clone()),
        );
        for id in overdue {
            let parent = self
                .active
                .get(&id)
                .map(|c| c.request.parent_session_id.clone())
                .or_else(|| {
                    self.pending
                        .get(&id)
                        .map(|c| c.request.parent_session_id.clone())
                });
            self.abandon(&id);
            if let Some(parent) = parent {
                self.quarantine_session(&parent);
            }
        }
        for drain in self
            .teardown_drains
            .values_mut()
            .filter(|d| d.deadline.is_some_and(|deadline| deadline <= now))
        {
            drain.abandon();
        }
    }

    pub(super) fn decline_internal(event: InternalEvent<R::Control>) {
        match event {
            InternalEvent::Started { respond_to, .. }
            | InternalEvent::Finalizing { respond_to, .. }
            | InternalEvent::SettleDeferredStart { respond_to, .. }
            | InternalEvent::ResolvedSubagentType { respond_to, .. } => {
                let _ = respond_to.send(false);
            }
            InternalEvent::ResumeSource { respond_to, .. } => {
                let _ = respond_to.send(SubagentResumeLookup::Missing);
            }
            InternalEvent::DropSpawnerClaim { .. } => {}
        }
    }

    fn decline_command(command: SubagentEvent) {
        match command {
            SubagentEvent::Spawn(spawn) => {
                spawn.request.cancel_token.cancel();
                let id = spawn.request.id;
                let _ = spawn.result_tx.send(SubagentResult::indeterminate(
                    &id,
                    &id,
                    "Coordinator shut down before registration.",
                ));
            }
            SubagentEvent::Query(r) => {
                let _ = r.respond_to.send(None);
            }
            SubagentEvent::WaitFor { respond_to, .. } => {
                let _ = respond_to.send(WorkerControlOutcome::Abandoned);
            }
            SubagentEvent::NativeAgent(r) => {
                let _ = r.respond_to.send(Err("Coordinator shut down.".to_owned()));
            }
            SubagentEvent::ListAgents(r) => {
                let _ = r.respond_to.send(ListAgentsOutput {
                    team_scope_id: r.identity.team_scope_id,
                    agents: Vec::new(),
                });
            }
            SubagentEvent::Cancel(r) => {
                let _ = r.respond_to.send(SubagentCancelOutcome::Abandoned);
            }
            SubagentEvent::ListActive(r) => {
                let _ = r.respond_to.send(Vec::new());
            }
            SubagentEvent::ListRunning(r) => {
                let _ = r.respond_to.send(Vec::new());
            }
            SubagentEvent::Completions(r) | SubagentEvent::PeekCompletions(r) => {
                let _ = r.respond_to.send(Vec::new());
            }
            SubagentEvent::TeardownSession { respond_to, .. } => {
                if let Some(tx) = respond_to {
                    let _ = tx.send(SubagentDrainOutcome::Abandoned);
                }
            }
            SubagentEvent::Outstanding(r) => {
                let _ = r.respond_to.send(incomplete());
            }
            SubagentEvent::WaitPromptDrained(r) => {
                let _ = r.respond_to.send(incomplete());
            }
            SubagentEvent::MarkUsageNotApplied(r) => {
                let _ = r.respond_to.send(());
            }
            SubagentEvent::RegistryCounts(r) => {
                let _ = r.respond_to.send(Default::default());
            }
            SubagentEvent::Inspect(r) => {
                let _ = r.respond_to.send(None);
            }
            SubagentEvent::SpawnedRefs(r) => {
                let _ = r.respond_to.send(Vec::new());
            }
            SubagentEvent::HandOffForeground(r) => {
                let _ = r.respond_to.send(Vec::new());
            }
            SubagentEvent::ValidateType(r) => {
                let _ = r
                    .respond_to
                    .send(SubagentValidateTypeOutcome::CoordinatorGone);
            }
            SubagentEvent::DescribeType(r) => {
                let _ = r.respond_to.send(SubagentDescribeOutcome::Unavailable);
            }
            SubagentEvent::LoopUnitActive(r) => {
                let _ = r.respond_to.send(false);
            }
            SubagentEvent::BeginSpawnBatch { .. }
            | SubagentEvent::SealSpawnBatch { .. }
            | SubagentEvent::ClearUsageNotApplied(_)
            | SubagentEvent::OpenSpawnAdmission { .. } => {}
        }
    }

    pub(super) fn abandon_tree(&mut self) {
        self.commands.close();
        self.internal_rx.close();
        if let Some(rx) = &mut self.active_message_ingress {
            rx.close();
            while let Ok(ingress) = rx.try_recv() {
                let _ = ingress
                    .request
                    .respond_to
                    .send(ActiveAgentMessageOutcome::ChannelClosed);
            }
        }
        while let Ok(command) = self.commands.try_recv() {
            Self::decline_command(command);
        }
        while let Ok(message) = self.internal_rx.try_recv() {
            Self::decline_internal(message.event);
        }
        self.resolve_queued_at_drop();
        for id in self.leaf_order(self.active.keys().chain(self.pending.keys()).cloned()) {
            self.abandon(&id);
        }
        for waiter in self.waiters.drain().flat_map(|(_, waiters)| waiters) {
            waiter.respond_to.abandon(None);
        }
        for (_, drain) in self.teardown_drains.drain() {
            for tx in drain.waiters {
                let _ = tx.send(SubagentDrainOutcome::Abandoned);
            }
        }
        for tx in self.drain_waiters.drain().flat_map(|(_, waiters)| waiters) {
            let _ = tx.send(incomplete());
        }
        for drain in self.workflow_cancel_waiters.drain(..) {
            let _ = drain.respond_to.send(SubagentCancelOutcome::Abandoned);
        }
        for (_, waiter) in self.native_waiters.drain() {
            let _ = waiter
                .respond_to
                .send(Err("Coordinator shut down.".to_owned()));
        }
        for pending in self.pending_wakes.drain().flat_map(|(_, pending)| pending) {
            let _ = pending
                .ingress
                .request
                .respond_to
                .send(ActiveAgentMessageOutcome::NotActiveOrFinalizing);
        }
        for future in self.validations.iter_mut() {
            if let Some(tx) = future.respond_to.take() {
                let _ = tx.send(SubagentValidateTypeOutcome::CoordinatorGone);
            }
        }
        for future in self.descriptions.iter_mut() {
            if let Some(tx) = future.respond_to.take() {
                let _ = tx.send(SubagentDescribeOutcome::Unavailable);
            }
        }
        for future in self.progress.iter_mut() {
            if let Some(super::super::coordinator_state::ProgressTarget::Inspect(tx)) =
                future.target.take()
            {
                let _ = tx.send(None);
            }
        }
        for (_, list) in self.list_requests.drain() {
            let _ = list.respond_to.send(Vec::new());
        }
        // These own their own revocation/response guards.
        self.active_messages.clear();
        self.spawn_ready.clear();
    }
}

fn incomplete() -> SubagentOutstandingReply {
    SubagentOutstandingReply {
        subagent_usage_not_applied: true,
        ..Default::default()
    }
}
