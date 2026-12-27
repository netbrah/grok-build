//! Native (named) v2 agent operations on the coordinator: the per-team
//! registry, message send/reuse, wait with activity summaries, and interrupt.
//!
//! Provenance: re-expressed from open-grok@240c99c9
//! `crates/codegen/xai-grok-tools/src/implementations/grok_build/task/coordinator/native.rs`.
//! Adaptations vs source: `NativeAgentRecord`/`NativeAgentSpawn` carry no
//! `reasoning_effort`/`service_tier` (spec D-9 — the v2 spawn input omits
//! them and the WT catalog advertises neither); `SubagentSpawnRequest`
//! carries the WT-specific `registered_tx` (left `None` here).

use super::super::types::{
    AgentMailboxIdentity, AgentMailboxMessage, AgentMessageDeliveryStatus, MAX_TEAM_MAILBOX_DEPTH,
    MAX_TEAM_MESSAGE_BYTES, NativeAgentOperation, NativeAgentRecord, NativeAgentRequest,
    NativeAgentSpawn, NativeMessageTriageDecision, NativeMessageTriageInput, SubagentOwner,
    SubagentRuntimeOverrides, SubagentSpawnRequest, TeamTopologyMode,
    clamp_native_wait_timeout_ms_with_bounds,
};
use super::*;
use serde_json::{Value, json};

pub(super) struct NativeWaiter {
    pub(super) deadline: tokio::time::Instant,
    pub(super) respond_to: oneshot::Sender<Result<Value, String>>,
}

pub fn valid_task_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name != "root"
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
}

pub fn valid_task_path(path: &str) -> bool {
    let Some(rest) = path.strip_prefix("/root/") else {
        return false;
    };
    !rest.is_empty() && rest.split('/').all(valid_task_name)
}

impl<R: ChildRunner> SubagentCoordinator<R> {
    /// Load the team's registry from the host exactly once, capping the
    /// number of restored entries and repairing each mailbox to the surviving
    /// record's identity.
    fn ensure_native_registry(&mut self, team: &str) -> Result<(), String> {
        if self.native_loaded.contains(team) {
            return Ok(());
        }
        let records = self.runner.load_native_agents(team)?;
        for record in records.into_iter().take(MAX_COMPLETED_ENTRIES / 2) {
            if !valid_task_path(&record.task_name)
                || uuid::Uuid::parse_str(&record.agent_id).is_err()
            {
                continue;
            }
            let key = MailboxKey {
                team_scope_id: team.to_owned(),
                agent_id: record.task_name.clone(),
            };
            let mailbox_key = MailboxKey {
                team_scope_id: team.to_owned(),
                agent_id: record.agent_id.clone(),
            };
            // R37: Grandfather existing >64 persisted mailbox entries instead of silently
            // truncating; emit explicit Rejected disposition for invalid/oversized entries.
            let mut messages = VecDeque::new();
            for message in &record.mailbox {
                if message.team_scope_id == team
                    && message.to_agent_id == record.agent_id
                    && message.native.is_some()
                    && message.body.len() <= MAX_TEAM_MESSAGE_BYTES
                {
                    messages.push_back(message.clone());
                } else {
                    self.runner
                        .on_agent_message(message, AgentMessageDeliveryStatus::Rejected);
                }
            }
            self.mailboxes.insert(mailbox_key, messages);
            self.native_names
                .insert(key.clone(), record.agent_id.clone());
            self.native_records.insert(key, record);
        }
        self.native_loaded.insert(team.to_owned());
        Ok(())
    }

    /// Best-effort registry write with the live mailboxes folded in.
    pub(super) fn persist_native_registry(&self, team: &str) {
        if !self.native_loaded.contains(team) {
            return;
        }
        let records: Vec<_> = self
            .native_records
            .iter()
            .filter(|(key, _)| key.team_scope_id == team)
            .map(|(_, record)| {
                let mut record = record.clone();
                let key = MailboxKey {
                    team_scope_id: team.to_owned(),
                    agent_id: record.agent_id.clone(),
                };
                record.mailbox = self
                    .mailboxes
                    .get(&key)
                    .map(|mailbox| mailbox.iter().cloned().collect())
                    .unwrap_or_default();
                record
            })
            .collect();
        if let Err(error) = self.runner.save_native_agents(team, &records) {
            tracing::warn!(%error, "Could not persist native agent registry");
        }
    }

    /// Name the incoming native spawn (validating the task name, enforcing the
    /// per-team cap, and reserving the name before admission). A spawn that
    /// reuses a name must carry `resume_from` matching the recorded agent.
    pub(super) fn register_native_spawn(
        &mut self,
        request: &mut SubagentRequest,
        spawner_child_id: Option<&str>,
        admit_residency: bool,
    ) -> Result<(), String> {
        if request.runtime_overrides.native_agent.is_none() {
            return Ok(());
        }
        self.ensure_native_registry(&request.parent_session_id)?;
        let parent_path = match spawner_child_id {
            Some(spawner_id) if spawner_id != request.parent_session_id => self
                .native_names
                .iter()
                .find(|(key, current)| {
                    key.team_scope_id == request.parent_session_id
                        && current.as_str() == spawner_id
                })
                .map(|(key, _)| key.agent_id.clone())
                .unwrap_or_else(|| "/root".to_owned()),
            _ => "/root".to_owned(),
        };
        let Some(options) = request.runtime_overrides.native_agent.as_mut() else {
            return Ok(());
        };
        let path = if request.resume_from.is_some() && valid_task_path(&options.task_name) {
            options.task_name.clone()
        } else {
            let name = options
                .task_name
                .strip_prefix("/root/")
                .unwrap_or(&options.task_name);
            if !valid_task_name(name) {
                return Err(
                    "task_name must contain lowercase letters, digits, or underscores; root is reserved"
                        .to_owned(),
                );
            }
            format!("{parent_path}/{name}")
        };
        let key = MailboxKey {
            team_scope_id: request.parent_session_id.clone(),
            agent_id: path.clone(),
        };
        if let Some(existing) = self.native_names.get(&key) {
            if request.resume_from.as_deref() != Some(existing) {
                return Err(format!(
                    "Task '{path}' already exists; use followup_task to reuse it"
                ));
            }
        } else if self
            .native_names
            .keys()
            .filter(|key| key.team_scope_id == request.parent_session_id)
            .count()
            >= MAX_COMPLETED_ENTRIES / 2
        {
            return Err("Named agent limit reached for this team".to_owned());
        }
        if admit_residency {
            self.admit_native_residency(request)?;
        }
        let Some(options) = request.runtime_overrides.native_agent.as_mut() else {
            return Ok(());
        };
        if let Some(message) = options.message.as_mut() {
            message.to_agent_id = request.id.clone();
            if let Some(native) = message.native.as_mut() {
                native.author = parent_path;
                native.recipient = path.clone();
            }
        }
        options.task_name = path;
        self.native_records.insert(
            key.clone(),
            NativeAgentRecord {
                task_name: options.task_name.clone(),
                agent_id: request.id.clone(),
                agent_type: request.subagent_type.clone(),
                model: request.runtime_overrides.model.clone(),
                cwd: request.cwd.clone(),
                mailbox: Vec::new(),
                queued_followup_ceiling: None,
            },
        );
        self.native_names.insert(key, request.id.clone());
        if request.resume_from.is_none() {
            self.persist_native_registry(&request.parent_session_id);
        }
        Ok(())
    }

    /// Canonical task path for an agent id within the caller's team.
    fn native_path(&self, identity: &AgentMailboxIdentity, id: &str) -> String {
        if id == identity.team_scope_id {
            return "/root".to_owned();
        }
        self.native_names
            .iter()
            .find(|(key, current)| {
                key.team_scope_id == identity.team_scope_id && current.as_str() == id
            })
            .map(|(key, _)| key.agent_id.clone())
            .unwrap_or_else(|| id.to_owned())
    }

    /// Reserve residency for any native team worker launch (direct start, queued promotion,
    /// or completed-child wake) against currently active/pending native workers (F-20/R38/F-32).
    pub(super) fn admit_native_residency(&self, request: &SubagentRequest) -> Result<(), String> {
        if request.runtime_overrides.native_agent.is_none() {
            return Ok(());
        }
        let active_native_ids: HashSet<String> = self
            .active
            .iter()
            .filter(|(_, child)| {
                child.request.parent_session_id == request.parent_session_id
                    && child.request.runtime_overrides.native_agent.is_some()
            })
            .map(|(id, _)| id.clone())
            .chain(
                self.pending
                    .iter()
                    .filter(|(_, child)| {
                        child.request.parent_session_id == request.parent_session_id
                            && child.request.runtime_overrides.native_agent.is_some()
                    })
                    .map(|(id, _)| id.clone()),
            )
            .collect();
        self.runner
            .admit_team_worker_residency(
                &request.parent_session_id,
                &request.id,
                request.resume_from.as_deref(),
                &active_native_ids,
            )
            .map(|_| ())
    }

    /// Resolve a model-supplied target (canonical path, relative name, or raw
    /// id) to an admitted native team member (or `/root`) the caller may address (R39).
    fn native_target(
        &self,
        identity: &AgentMailboxIdentity,
        target: &str,
    ) -> Result<String, String> {
        if target == "/root" || target == "root" || target == identity.team_scope_id {
            return Ok(identity.team_scope_id.clone());
        }
        let path = if target.starts_with('/') {
            target.to_owned()
        } else {
            format!(
                "{}/{}",
                self.native_path(identity, &identity.agent_id),
                target
            )
        };
        let key = MailboxKey {
            team_scope_id: identity.team_scope_id.clone(),
            agent_id: path,
        };
        let resolved = self
            .native_names
            .get(&key)
            .map(String::as_str)
            .unwrap_or(target);
        if resolved == identity.agent_id {
            return Ok(resolved.to_owned());
        }
        let is_team_member = self.native_records.iter().any(|(key, record)| {
            key.team_scope_id == identity.team_scope_id && record.agent_id == resolved
        }) || self.active.get(resolved).is_some_and(|child| {
            child.request.parent_session_id == identity.team_scope_id
                && child.request.runtime_overrides.native_agent.is_some()
        }) || self.pending.get(resolved).is_some_and(|child| {
            child.request.parent_session_id == identity.team_scope_id
                && child.request.runtime_overrides.native_agent.is_some()
        }) || self.completed.get(resolved).is_some_and(|child| {
            child.request.parent_session_id == identity.team_scope_id
                && child.request.runtime_overrides.native_agent.is_some()
        }) || self.queued.iter().any(|queued| {
            queued.request.id == resolved
                && queued.request.parent_session_id == identity.team_scope_id
                && queued.request.runtime_overrides.native_agent.is_some()
        });
        if is_team_member {
            Ok(resolved.to_owned())
        } else {
            Err(format!(
                "Target '{target}' is not an admitted native team member in this session"
            ))
        }
    }

    fn native_caller(&self, identity: &AgentMailboxIdentity) -> Option<&ActiveChild<R::Control>> {
        self.active
            .get(&identity.agent_id)
            .or_else(|| self.active_child_for_session(&identity.agent_id))
            .filter(|child| {
                child.request.parent_session_id == identity.team_scope_id
                    && child.request.runtime_overrides.native_agent.is_some()
            })
    }

    pub(super) fn handle_native_agent(&mut self, request: NativeAgentRequest) {
        let NativeAgentRequest {
            identity,
            operation,
            respond_to,
        } = request;
        if identity.agent_id != identity.team_scope_id && self.native_caller(&identity).is_none() {
            let _ = respond_to.send(Err("Calling agent is not active in this team".to_owned()));
            return;
        }
        if let Err(error) = self.ensure_native_registry(&identity.team_scope_id) {
            let _ = respond_to.send(Err(error));
            return;
        }
        let result = match operation {
            NativeAgentOperation::List { path_prefix } => {
                let prefix = path_prefix.as_deref().unwrap_or("/root");
                if prefix != "/root" && !valid_task_path(prefix) {
                    Err("path_prefix must be a canonical task path without a trailing slash"
                        .to_owned())
                } else {
                    let mut agents: Vec<_> = self
                        .list_agents(&identity)
                        .agents
                        .into_iter()
                        .filter_map(|agent| {
                            let path = self.native_path(&identity, &agent.agent_id);
                            if path != prefix
                                && !path
                                    .strip_prefix(prefix)
                                    .is_some_and(|tail| tail.starts_with('/'))
                            {
                                return None;
                            }
                            if !agent.is_root
                                && !self
                                    .native_names
                                    .values()
                                    .any(|id| id == &agent.agent_id)
                            {
                                return None;
                            }
                            Some(json!({
                                "task_name": path,
                                "agent_id": agent.agent_id,
                                "status": agent.status,
                                "agent_type": agent.subagent_type,
                                "worktree_path": agent.worktree_path,
                            }))
                        })
                        .collect();
                    for (key, record) in &self.native_records {
                        if key.team_scope_id == identity.team_scope_id
                            && (record.task_name == prefix
                                || record
                                    .task_name
                                    .strip_prefix(prefix)
                                    .is_some_and(|tail| tail.starts_with('/')))
                            && !agents
                                .iter()
                                .any(|agent| agent["agent_id"].as_str() == Some(&record.agent_id))
                        {
                            agents.push(json!({
                                "task_name": record.task_name,
                                "agent_id": record.agent_id,
                                "agent_type": record.agent_type,
                                "status": "unloaded",
                            }));
                        }
                    }
                    Ok(json!({"agents": agents}))
                }
            }
            NativeAgentOperation::Message { target, message } => {
                match self.send_native_message(&identity, &target, message) {
                    Ok((value, Some(started))) => {
                        tokio::spawn(async move {
                            let result = match started.await {
                                Ok(result) if result.success => Ok(value),
                                Ok(result) => Err(result
                                    .error
                                    .unwrap_or_else(|| "Agent could not be resumed".to_owned())),
                                Err(_) => {
                                    Err("Agent initialization response was dropped".to_owned())
                                }
                            };
                            let _ = respond_to.send(result);
                        });
                        return;
                    }
                    Ok((value, None)) => Ok(value),
                    Err(error) => Err(error),
                }
            }
            NativeAgentOperation::Interrupt { target } => {
                // F-20: Enforce HubAndSpoke topology on interrupt_agent as well as send_message.
                if self.runner.team_topology(&identity.team_scope_id)
                    == Some(TeamTopologyMode::HubAndSpoke)
                    && identity.agent_id != identity.team_scope_id
                {
                    Err("HubAndSpoke topology only permits /root to interrupt workers".to_owned())
                } else {
                    self.native_target(&identity, &target).and_then(|target| {
                        if target == identity.agent_id {
                            return Err("Agents cannot interrupt themselves".to_owned());
                        }
                        if target == identity.team_scope_id {
                            return Err("The root agent cannot be interrupted by an agent".to_owned());
                        }
                        let previous_status = if let Some(child) = self.active.get(&target) {
                            if !child.control.interrupt() {
                                return Err(
                                    "This host cannot interrupt an agent without terminating it"
                                        .to_owned(),
                                );
                            }
                            "running".to_owned()
                        } else if let Some(child) = self.pending.get_mut(&target) {
                            child.disposition.cancel();
                            child.cancellation.cancel();
                            self.reject_spawn_ready_ids(std::slice::from_ref(&target));
                            "pending".to_owned()
                        } else if self.remove_queued(|request| request.id == target) > 0 {
                            "queued".to_owned()
                        } else {
                            self.completed
                                .get(&target)
                                .map(|child| child.result.status().to_owned())
                                .unwrap_or_else(|| "unloaded".to_owned())
                        };
                        Ok(json!({"previous_status": previous_status}))
                    })
                }
            }
            NativeAgentOperation::Wait { timeout_ms } => {
                let key = MailboxKey::from(&identity);
                if let Some(updates) = self.native_activity.remove(&key) {
                    Ok(json!({"updates": updates, "timed_out": false}))
                } else if timeout_ms == 0 {
                    Ok(json!({"updates": [], "timed_out": true}))
                } else {
                    // Enforce [10_000, 3_600_000] ms safety rails with optional [agent_teams] bounds.
                    let (min_override, max_override) =
                        self.runner.team_wait_timeout_bounds(&identity.team_scope_id);
                    let clamped_ms = clamp_native_wait_timeout_ms_with_bounds(
                        timeout_ms,
                        min_override,
                        max_override,
                    );
                    if let Some(previous) = self.native_waiters.insert(
                        key,
                        NativeWaiter {
                            deadline: tokio::time::Instant::now()
                                + std::time::Duration::from_millis(clamped_ms),
                            respond_to,
                        },
                    ) {
                        let _ = previous.respond_to.send(Ok(json!({
                            "updates": [],
                            "interrupted": true,
                            "timed_out": false,
                        })));
                    }
                    return;
                }
            }
        };
        let _ = respond_to.send(result);
    }

    /// Send a native message to a target agent. Reuse of a completed named
    /// agent re-spawns it under a fresh id (`resume_from` keeps the original),
    /// moves its mailbox, and returns the started response for the caller to
    /// await. Never increments subagent depth (spec Q6: the resumption is the
    /// same named agent continuing).
    fn send_native_message(
        &mut self,
        identity: &AgentMailboxIdentity,
        target: &str,
        message: AgentMailboxMessage,
    ) -> Result<(Value, Option<oneshot::Receiver<SubagentResult>>), String> {
        self.send_native_message_at(identity, target, message, None)
    }

    fn send_native_message_at(
        &mut self,
        identity: &AgentMailboxIdentity,
        target: &str,
        mut message: AgentMailboxMessage,
        insert_at: Option<usize>,
    ) -> Result<(Value, Option<oneshot::Receiver<SubagentResult>>), String> {
        let mut started = None;
        if message.team_scope_id != identity.team_scope_id
            || message.from_agent_id != identity.agent_id
            || message.native.is_none()
        {
            return Err(
                "Native message identity does not match the calling session".to_owned()
            );
        }
        if message.body.trim().is_empty() || message.body.len() > MAX_TEAM_MESSAGE_BYTES {
            return Err(format!(
                "Agent message body must be non-empty and at most {MAX_TEAM_MESSAGE_BYTES} bytes"
            ));
        }
        let mut target = self.native_target(identity, target)?;
        if target == identity.agent_id {
            return Err("Agents cannot send messages to themselves".to_owned());
        }
        if self.runner.team_topology(&identity.team_scope_id)
            == Some(TeamTopologyMode::HubAndSpoke)
            && identity.agent_id != identity.team_scope_id
            && target != identity.team_scope_id
        {
            return Err(
                "HubAndSpoke topology only permits messages to or from /root".to_owned(),
            );
        }
        if target == identity.team_scope_id && message.kind.triggers_turn() {
            return Err("Follow-up tasks cannot target the root agent".to_owned());
        }
        let pre_key = MailboxKey {
            team_scope_id: identity.team_scope_id.clone(),
            agent_id: target.clone(),
        };
        let recipient_running = target == identity.team_scope_id
            || self.active.contains_key(&target)
            || self.pending.contains_key(&target)
            || self.queued.contains_id(&target);
        let recipient_draining = self.teardown_drains.contains_key(&identity.team_scope_id)
            || self.retiring.contains_key(&target);
        let recipient_idle_parked = !recipient_running && !recipient_draining;
        let recipient_active_turns =
            u32::from(self.active.contains_key(&target) || self.pending.contains_key(&target));
        let (pending_non_urgent_from_sender, supersedes_pending_notify) = self
            .mailboxes
            .get(&pre_key)
            .map(|mailbox| {
                let pending = mailbox
                    .iter()
                    .filter(|m| m.from_agent_id == identity.agent_id && !m.kind.triggers_turn())
                    .count();
                let supersedes = mailbox
                    .iter()
                    .rev()
                    .find(|m| m.from_agent_id == identity.agent_id && !m.kind.triggers_turn())
                    .is_some_and(|last| last.body == message.body);
                (pending, supersedes)
            })
            .unwrap_or((0, false));
        let triage = self
            .runner
            .triage_native_message(&NativeMessageTriageInput {
                sender_id: &identity.agent_id,
                recipient_id: &target,
                recipient_running,
                recipient_idle_parked,
                recipient_draining,
                recipient_active_turns,
                trigger_turn: message.kind.triggers_turn(),
                pending_non_urgent_from_sender,
                supersedes_pending_notify,
            });
        let defer_queued = match triage {
            NativeMessageTriageDecision::ExplicitlyRejected { reason } => {
                self.runner
                    .on_agent_message(&message, AgentMessageDeliveryStatus::Rejected);
                return Err(format!("Message explicitly rejected: {reason}"));
            }
            NativeMessageTriageDecision::DropSuperseded { reason } => {
                return Ok((
                    json!({
                        "message_id": message.message_id,
                        "status": "superseded",
                        "reason": reason,
                    }),
                    None,
                ));
            }
            NativeMessageTriageDecision::WakeNow => false,
            NativeMessageTriageDecision::DeferQueued => true,
        };
        let author = self.native_path(identity, &identity.agent_id);
        let recipient = self.native_path(identity, &target);
        let name_key = MailboxKey {
            team_scope_id: identity.team_scope_id.clone(),
            agent_id: recipient.clone(),
        };
        if let Some(native) = message.native.as_mut() {
            native.author = author.clone();
            native.recipient = recipient;
        }
        let reusable = self
            .completed
            .get(&target)
            .map(|completed| completed.request.clone())
            .or_else(|| {
                if self.pending.contains_key(&target)
                    || self.active.contains_key(&target)
                    || self.queued.contains_id(&target)
                {
                    return None;
                }
                self.native_records
                    .iter()
                    .find(|(key, record)| {
                        key.team_scope_id == identity.team_scope_id && record.agent_id == target
                    })
                    .map(|(_, record)| SubagentRequest {
                        id: target.clone(),
                        parent_session_id: identity.team_scope_id.clone(),
                        parent_prompt_id: None,
                        prompt: String::new(),
                        description: record.task_name.clone(),
                        subagent_type: record.agent_type.clone(),
                        resume_from: None,
                        cwd: record.cwd.clone(),
                        runtime_overrides: SubagentRuntimeOverrides {
                            model: record.model.clone(),
                            spawn_depth: u32::try_from(
                                record.task_name.matches('/').count().saturating_sub(1),
                            )
                            .ok()
                            .filter(|depth| *depth > 0),
                            native_agent: Some(NativeAgentSpawn {
                                task_name: record.task_name.clone(),
                                ..Default::default()
                            }),
                            ..Default::default()
                        },
                        run_in_background: true,
                        surface_completion: true,
                        await_to_completion: false,
                        fork_context: false,
                        context: xai_tool_types::SubagentContextRequest::FRESH,
                        owner: SubagentOwner::Task,
                        cancel_token: tokio_util::sync::CancellationToken::new(),
                        spawn_root: Default::default(),
                        tool_call_id: None,
                    })
            });
        if let Some(reusable) = reusable
            && triage == NativeMessageTriageDecision::WakeNow
            && message.kind.triggers_turn()
        {
            if reusable.runtime_overrides.native_agent.is_none() {
                return Err(
                    "Only named native agents can be reused with followup_task".to_owned(),
                );
            }
            if self
                .mailboxes
                .get(&pre_key)
                .is_some_and(|mailbox| mailbox.len() >= MAX_TEAM_MAILBOX_DEPTH)
            {
                return Err(format!(
                    "Recipient mailbox is full (maximum {MAX_TEAM_MAILBOX_DEPTH} messages)"
                ));
            }
            if self
                .spawn_blocked_sessions
                .contains(&identity.team_scope_id)
            {
                return Err("The parent session is stopped".to_owned());
            }
            let mut resumed = reusable;
            if let Some(ceiling) = self
                .native_records
                .get(&name_key)
                .and_then(|record| record.queued_followup_ceiling)
            {
                resumed.runtime_overrides.restrict_to(ceiling);
            }
            // Reuse keeps the name, mints a fresh id, and resumes from the
            // recorded agent (Q6: no depth increment on the resumption).
            resumed.id = uuid::Uuid::now_v7().to_string();
            resumed.resume_from = Some(target.clone());
            resumed.prompt =
                "Continue with the new follow-up task in your agent inbox.".to_owned();
            if identity.agent_id == identity.team_scope_id {
                resumed.parent_prompt_id = message
                    .native
                    .as_ref()
                    .and_then(|native| native.trigger_prompt_id.clone());
            } else {
                // A queued follow-up can outlive its sender. Never treat an
                // expired child identity as a new root with no ceiling.
                let caller = self
                    .native_caller(identity)
                    .ok_or_else(|| "Calling agent is not active in this team".to_owned())?;
                resumed.parent_session_id = caller.child_session_id.clone();
            }
            resumed.cancel_token = tokio_util::sync::CancellationToken::new();
            resumed.run_in_background = true;
            if let Some(native) = resumed.runtime_overrides.native_agent.as_mut() {
                native.message = None;
            }
            let new_target = resumed.id.clone();
            let (result_tx, mut response_rx) = oneshot::channel();
            self.handle_spawn(SubagentSpawnRequest {
                request: Box::new(resumed),
                result_tx,
                registered_tx: None,
            });
            if !self.pending.contains_key(&new_target)
                && !self.active.contains_key(&new_target)
                && !self.queued.contains_id(&new_target)
            {
                return Err(response_rx
                    .try_recv()
                    .ok()
                    .and_then(|result| result.error)
                    .unwrap_or_else(|| "Agent could not be resumed".to_owned()));
            }
            started = Some(response_rx);
            let old_key = MailboxKey {
                team_scope_id: identity.team_scope_id.clone(),
                agent_id: target,
            };
            let new_key = MailboxKey {
                team_scope_id: identity.team_scope_id.clone(),
                agent_id: new_target.clone(),
            };
            if let Some(mailbox) = self.mailboxes.remove(&old_key) {
                self.mailboxes
                    .entry(new_key)
                    .or_default()
                    .extend(mailbox.into_iter().map(|mut message| {
                        message.to_agent_id = new_target.clone();
                        message
                    }));
            }
            target = new_target;
        }
        message.to_agent_id = target.clone();
        let key = MailboxKey {
            team_scope_id: identity.team_scope_id.clone(),
            agent_id: target.clone(),
        };
        // R35: Enforce recipient FIFO and 64-item bound across both workers and /root.
        // - For workers: `DeferQueued` strictly stays in the recipient FIFO (`Queued`) without
        //   bypassing onto live command channels. Even on `WakeNow`, if older mail is already
        //   queued, preserve FIFO order by appending to the mailbox.
        // - For /root: enqueue into root's bounded FIFO first, then drain front-to-back via
        //   `deliver_root_followup`; if root cannot accept right now, the message stays queued
        //   in root's FIFO instead of disappearing.
        let delivered = if target == identity.team_scope_id {
            let msg_id = message.message_id.clone();
            self.enqueue_agent_message_at(key.clone(), message.clone(), insert_at)?;
            let mut delivered_this = false;
            if let Some(mailbox) = self.mailboxes.get_mut(&key) {
                while let Some(front) = mailbox.front() {
                    if self.runner.deliver_root_followup(&target, front) {
                        if let Some(sent) = mailbox.pop_front()
                            && sent.message_id == msg_id
                        {
                            delivered_this = true;
                        }
                    } else {
                        break;
                    }
                }
                if mailbox.is_empty() {
                    self.mailboxes.remove(&key);
                }
            }
            delivered_this
        } else if defer_queued {
            self.enqueue_agent_message_at(key.clone(), message.clone(), insert_at)?;
            false
        } else if let Some(child) = self.active.get(&target) {
            if !child.control.accepts_native_message(&message) {
                return Err(
                    "Encrypted agent messages cannot cross the target provider boundary"
                        .to_owned(),
                );
            }
            let has_backlog = self.mailboxes.get(&key).is_some_and(|m| !m.is_empty());
            if !has_backlog && child.control.deliver_followup(&message) {
                true
            } else {
                self.enqueue_agent_message_at(key.clone(), message.clone(), insert_at)?;
                false
            }
        } else {
            self.enqueue_agent_message_at(key.clone(), message.clone(), insert_at)?;
            false
        };
        if !delivered && target != identity.team_scope_id {
            // Queued follow-ups drain in strict FIFO order on the next turn.
            if message.kind.triggers_turn()
                && self.active.contains_key(&target)
                && let Some(ceiling) = self
                    .native_caller(identity)
                    .map(|caller| caller.request.runtime_overrides.ceiling())
                && let Some(record) = self.native_records.get_mut(&name_key)
            {
                record.queued_followup_ceiling = Some(
                    record
                        .queued_followup_ceiling
                        .unwrap_or_default()
                        .intersect(ceiling),
                );
            }
        }
        let status = if delivered {
            AgentMessageDeliveryStatus::Delivered
        } else {
            AgentMessageDeliveryStatus::Queued
        };
        self.runner.on_agent_message(&message, status);
        if target != identity.team_scope_id {
            self.runner
                .touch_team_worker_residency(&identity.team_scope_id, &target);
        }
        self.record_native_activity(key, author);
        self.persist_native_registry(&identity.team_scope_id);
        Ok((
            json!({"message_id": message.message_id, "status": status}),
            started,
        ))
    }

    /// Record mailbox activity for the waiting side: a live waiter is answered
    /// immediately; otherwise the source path is remembered for the next poll.
    fn record_native_activity(&mut self, key: MailboxKey, source: String) {
        if let Some(waiter) = self.native_waiters.remove(&key) {
            let result = Ok(json!({"updates": [source.clone()], "timed_out": false}));
            if waiter.respond_to.send(result).is_ok() {
                return;
            }
        }
        let activity = self.native_activity.entry(key).or_default();
        if !activity.contains(&source) {
            activity.push(source);
        }
    }

    /// Completion hook: surface the finished name to waiters, fold a queued
    /// follow-up into a resumption, or retire a failed spawn's name so the
    /// mailbox mail is rejected rather than rotting.
    pub(super) fn notify_native_completion(
        &mut self,
        request: &SubagentRequest,
        spawner_session_id: Option<&str>,
    ) {
        if let Some(native) = &request.runtime_overrides.native_agent
            && self.native_loaded.contains(&request.parent_session_id)
        {
            let notify_agent_id = spawner_session_id
                .unwrap_or(&request.parent_session_id)
                .to_owned();
            self.record_native_activity(
                MailboxKey {
                    team_scope_id: request.parent_session_id.clone(),
                    agent_id: notify_agent_id,
                },
                native.task_name.clone(),
            );
            if self
                .completed
                .get(&request.id)
                .is_some_and(|child| child.effective_model_id.is_empty())
            {
                // The child never actually started (no resolved model): retire
                // the name and reject its queued mail, or hand it back to the
                // resume source when this was a resumption.
                let name_key = MailboxKey {
                    team_scope_id: request.parent_session_id.clone(),
                    agent_id: native.task_name.clone(),
                };
                let mailbox_key = MailboxKey {
                    team_scope_id: request.parent_session_id.clone(),
                    agent_id: request.id.clone(),
                };
                self.runner
                    .release_team_worker_residency(&request.parent_session_id, Some(&request.id));
                let messages = self.mailboxes.remove(&mailbox_key).unwrap_or_default();
                if let Some(source) = &request.resume_from {
                    self.native_names.insert(name_key.clone(), source.clone());
                    if let Some(record) = self.native_records.get_mut(&name_key) {
                        record.agent_id = source.clone();
                    }
                    let key = MailboxKey {
                        team_scope_id: request.parent_session_id.clone(),
                        agent_id: source.clone(),
                    };
                    for mut message in messages {
                        if message.kind.triggers_turn() {
                            self.runner
                                .on_agent_message(&message, AgentMessageDeliveryStatus::Rejected);
                        } else {
                            message.to_agent_id = source.clone();
                            let mailbox = self.mailboxes.entry(key.clone()).or_default();
                            if mailbox.len() >= MAX_TEAM_MAILBOX_DEPTH {
                                self.runner.on_agent_message(
                                    &message,
                                    AgentMessageDeliveryStatus::Rejected,
                                );
                            } else {
                                mailbox.push_back(message);
                            }
                        }
                    }
                } else {
                    self.native_names.remove(&name_key);
                    self.native_records.remove(&name_key);
                    for message in messages {
                        self.runner
                            .on_agent_message(&message, AgentMessageDeliveryStatus::Rejected);
                    }
                }
                self.persist_native_registry(&request.parent_session_id);
                return;
            }
            let key = MailboxKey {
                team_scope_id: request.parent_session_id.clone(),
                agent_id: request.id.clone(),
            };
            let team_scope_id = request.parent_session_id.clone();
            let (followup_index, has_any_followup) = self
                .mailboxes
                .get(&key)
                .map(|mailbox| {
                    let any = mailbox.iter().any(|message| message.kind.triggers_turn());
                    let eligible = mailbox.iter().position(|message| {
                        if !message.kind.triggers_turn() {
                            return false;
                        }
                        if message.from_agent_id == team_scope_id {
                            return true;
                        }
                        let identity = AgentMailboxIdentity {
                            team_scope_id: team_scope_id.clone(),
                            agent_id: message.from_agent_id.clone(),
                        };
                        self.native_caller(&identity).is_some()
                    });
                    (eligible, any)
                })
                .unwrap_or((None, false));
            let followup = followup_index.and_then(|index| {
                self.mailboxes
                    .get_mut(&key)
                    .and_then(|mailbox| mailbox.remove(index).map(|message| (index, message)))
            });
            if let Some((index, message)) = followup {
                let identity = AgentMailboxIdentity {
                    team_scope_id: team_scope_id.clone(),
                    agent_id: message.from_agent_id.clone(),
                };
                let mut message_backup = message.clone();
                if let Err(error) =
                    self.send_native_message_at(&identity, &request.id, message, Some(index))
                {
                    tracing::warn!("Could not resume agent for queued follow-up: {error}");
                    // Preserve NoSilentMailboxLoss & F-33: resolve the worker's current agent_id
                    // (in case send_native_message_at migrated the mailbox from old_id -> new_id
                    // before failing), restore to the current mailbox, or emit Rejected.
                    if !error.starts_with("Message explicitly rejected:") {
                        let current_agent_id = self
                            .native_names
                            .get(&MailboxKey {
                                team_scope_id: team_scope_id.clone(),
                                agent_id: native.task_name.clone(),
                            })
                            .cloned()
                            .unwrap_or_else(|| request.id.clone());
                        message_backup.to_agent_id = current_agent_id.clone();
                        let current_key = MailboxKey {
                            team_scope_id: team_scope_id.clone(),
                            agent_id: current_agent_id,
                        };
                        if self
                            .enqueue_agent_message_at(
                                current_key,
                                message_backup.clone(),
                                Some(index),
                            )
                            .is_err()
                        {
                            self.runner.on_agent_message(
                                &message_backup,
                                AgentMessageDeliveryStatus::Rejected,
                            );
                        }
                    }
                }
            } else if has_any_followup {
                // F-33: Drain orphaned peer follow-ups whose sender has already exited with
                // explicit Rejected disposition so they do not sit dead in the mailbox forever.
                let mut orphaned = Vec::new();
                if let Some(mailbox) = self.mailboxes.get_mut(&key) {
                    let mut i = 0;
                    while i < mailbox.len() {
                        if mailbox[i].kind.triggers_turn() {
                            if let Some(msg) = mailbox.remove(i) {
                                orphaned.push(msg);
                            }
                        } else {
                            i += 1;
                        }
                    }
                    if mailbox.is_empty() {
                        self.mailboxes.remove(&key);
                    }
                }
                for msg in &orphaned {
                    self.runner
                        .on_agent_message(msg, AgentMessageDeliveryStatus::Rejected);
                }
                tracing::warn!(
                    orphaned = orphaned.len(),
                    "Drained orphaned peer follow-up(s) whose sending agent is no longer active"
                );
            }
            self.persist_native_registry(&request.parent_session_id);
        }
    }

    /// Expire native waiters past their (already-clamped) deadline or with a
    /// dropped responder.
    pub(super) fn expire_native_waiters(&mut self) {
        let now = tokio::time::Instant::now();
        for (_, waiter) in self
            .native_waiters
            .extract_if(|_, waiter| waiter.deadline <= now || waiter.respond_to.is_closed())
        {
            let _ = waiter
                .respond_to
                .send(Ok(json!({"updates": [], "timed_out": true})));
        }
    }

    /// Interrupt and clear every parked `wait_agent` waiter for `team_scope_id`
    /// so root Stop (`cancel_parent_session`) and `TeardownSession` wake waiters
    /// cleanly instead of silently dropping their channels or leaving them parked.
    pub(super) fn interrupt_native_waiters_for_session(&mut self, team_scope_id: &str) {
        let closed_waiters: Vec<_> = self
            .native_waiters
            .extract_if(|key, _| key.team_scope_id == team_scope_id)
            .map(|(_, waiter)| waiter)
            .collect();
        for waiter in closed_waiters {
            let _ = waiter.respond_to.send(Ok(json!({
                "updates": [],
                "interrupted": true,
                "timed_out": false,
            })));
        }
    }
}
