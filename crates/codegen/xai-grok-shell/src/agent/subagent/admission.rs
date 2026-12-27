//! The parent grants authority to run one attempt. A child contract is immutable
//! across lease changes. A same-session wake gets its own, possibly narrower,
//! admission and terminal receipt under the original contract.
use super::*;
use crate::session::{
    persistence::{self, PersistenceMsg, store_actor},
    storage::{JsonlStorageAdapter, journal_v2::child},
};
use serde::{Deserialize, Serialize};
use std::io;
use xai_grok_agent::config::AgentDefinition;
use xai_grok_session_kernel::frame::SegmentCutRef;
use xai_grok_tools::{
    contract::SideEffects, implementations::grok_build::task::coordinator::Ending,
    registry::types::FinalizedToolset, util::spill::scrub,
};

pub(super) const LIMIT: usize = 50_000;

#[derive(Clone)]
pub(super) struct ParentStore {
    pub tx: mpsc::UnboundedSender<PersistenceMsg>,
    pub dir: PathBuf,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SubagentContract {
    pub schema_version: u8,
    pub child: String,
    pub parent: String,
    pub root: String,
    pub spawner: String,
    pub attempt: String,
    pub subagent_type: String,
    pub tier: u8,
    pub task_digest: String,
    pub ceiling: SubagentInheritedCeiling,
    pub allowed_tools: Vec<String>,
    pub runtime: String,
    pub depth: u32,
    pub model: String,
    pub binding_ref: String,
    pub workspace: String,
    pub isolation: bool,
    pub fork: Option<child::ForkRef>,
    pub resume_from: Option<String>,
    pub resumable: bool,
    pub group: Option<String>,
    pub time_limit_ms: Option<u64>,
    pub spawning_turn: Option<String>,
    /// Explicit team membership scope persisted on first lease for cold-revive contract preservation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team_id: Option<String>,
    /// Team member role persisted on first lease (`ColdReviveContractPreserved`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team_role: Option<String>,
    /// Team topology mode (`"hub_and_spoke"` or `"peer_mesh"`) persisted on first lease.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topology_mode: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Admission {
    contract_digest: String,
    intent_digest: String,
    contract_cut: Option<SegmentCutRef>,
}

#[derive(Clone)]
pub(super) struct Admitted {
    pub contract: SubagentContract,
    admission: Admission,
    // Keep the actual writer alive across the bootstrap handoff and throughout
    // mod execution. Journal::acquire shares the already fenced owner.
    _writer: Option<JsonlStorageAdapter>,
}

#[derive(Serialize, Deserialize)]
struct Terminal {
    admission_digest: String,
    rank: u8,
    output_digest: String,
    output_ref: Option<String>,
    preview: String,
    error: Option<String>,
    tokens: u64,
    total_tokens: u64,
    output_tokens: u64,
    #[serde(default)]
    output_usage_incomplete: bool,
    turns: u32,
    tool_calls: u32,
    duration_ms: u64,
    remaining_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    time_limit_reminded: bool,
}

#[derive(Serialize, Deserialize)]
struct ParentTerminal {
    child_cut: Option<SegmentCutRef>,
    terminal: Terminal,
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn digest(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

pub(super) fn key(child: &str, attempt: &str, phase: &str) -> String {
    format!("worker/{child}/{attempt}/{phase}")
}

impl SubagentContract {
    fn key(&self, phase: &str) -> String {
        key(&self.child, &self.attempt, phase)
    }

    fn info(&self) -> SessionInfo {
        SessionInfo {
            id: acp::SessionId::new(self.child.clone()),
            cwd: self.workspace.clone(),
        }
    }

    fn dir(&self) -> PathBuf {
        persistence::session_dir(&self.info())
    }

    fn validate_source(&self, source: &ResumeSourceData, parent: &str) -> io::Result<()> {
        if self.schema_version != 1
            || self.tier != 2
            || !self.resumable
            || self.parent != parent
            || self.root != parent
            || self.child != source.child_session_id
            || self.child != source.subagent_id
            || self.workspace != source.child_cwd
            || self.isolation != source.worktree_path.is_some()
            || self.subagent_type != source.subagent_type
            || source.model_id.as_deref() != Some(&self.model)
            || self.ceiling.permission_ceiling.is_none()
            || self.binding_ref != binding(&self.model, &self.runtime)
            || self.spawner.is_empty()
            || self.child == self.parent
            || self.depth == 0
            || self.attempt.is_empty()
        {
            return Err(invalid(
                "source does not match the admitted subagent contract",
            ));
        }
        Ok(())
    }
}

fn readonly_id(id: &str) -> bool {
    matches!(
        id,
        "GrokBuild:read_file" | "GrokBuild:list_dir" | "GrokBuild:grep" | "GrokBuild:todo_write"
    )
}

/// TodoWrite uses the actor's own resource map with persistence disabled.
pub(super) fn stateless(
    request: &SubagentRequest,
    definition: &AgentDefinition,
    isolated: bool,
    revival: bool,
) -> bool {
    definition.is_builtin_reader(&request.subagent_type)
        && !isolated
        && !revival
        && !request.fork_context
        && request.context.resolve(None) == xai_tool_types::SubagentContextMode::Fresh
        && request.runtime_overrides.native_agent.is_none()
        && request.runtime_overrides.loop_task_id.is_none()
        && !request.owner.is_workflow()
        && definition.plugin_name.is_none()
        && definition.hooks.is_none()
        && definition.memory.is_none()
        && definition.mcp_servers.is_empty()
        && !definition.child_permission_ceiling().allow_mutations
        && !definition.tool_config.tools.is_empty()
        && definition
            .tool_config
            .tools
            .iter()
            .all(|tool| tool.kind.is_some() && readonly_id(&tool.id))
}

pub(super) fn check_inventory(toolset: &FinalizedToolset) -> bool {
    let inventory = toolset.inventory();
    toolset.tool_definitions().iter().all(|tool| {
        toolset
            .registered_identity(&tool.function.name)
            .is_some_and(|registered| {
                readonly_id(&registered.tool_id)
                    && (registered.tool_id == "GrokBuild:todo_write"
                        || inventory
                            .contract(&tool.function.name)
                            .is_some_and(|c| c.side_effects() == SideEffects::Read))
            })
    })
}

pub(super) struct Revival {
    pub contract: SubagentContract,
    pub remaining_ms: Option<u64>,
    pub time_limit_reminded: bool,
}

impl ParentStore {
    pub(super) async fn write(&self, id: &str, bytes: Vec<u8>) -> io::Result<()> {
        store_actor::record_receipt(&self.tx, id, bytes).await
    }

    /// Never trust meta.json alone. A grant must be traceable through both
    /// journals, including the original lease-bound contract and source cut.
    pub(super) async fn revive(
        &self,
        source: &ResumeSourceData,
        parent: &str,
    ) -> io::Result<Revival> {
        let dir = persistence::session_dir(&SessionInfo {
            id: acp::SessionId::new(source.child_session_id.clone()),
            cwd: source.child_cwd.clone(),
        });
        let (bytes, first) = child::contract(&dir).await?;
        let original: SubagentContract = serde_json::from_slice(&bytes)?;
        original.validate_source(source, parent)?;
        if original.fork != child::fork(&dir).await? {
            return Err(invalid("child fork does not match original contract"));
        }
        let records = child::receipts(&self.dir).await?;
        let mut selected = None;
        let prefix = format!("worker/{}/", original.child);
        let index = records
            .iter()
            .map(|(k, v)| (k.as_str(), v))
            .collect::<HashMap<_, _>>();
        for (id, data) in &records {
            if !id.starts_with(&prefix) || !id.ends_with("/intent") {
                continue;
            }
            let current: SubagentContract = serde_json::from_slice(data)?;
            if current.key("intent") != *id {
                return Err(invalid("invalid child intent identity"));
            }
            let Some(accepted) = index.get(current.key("admitted").as_str()) else {
                continue;
            };
            current.validate_source(source, parent)?;
            if current.runtime != original.runtime || current.binding_ref != original.binding_ref {
                return Err(invalid("child runtime or binding changed"));
            }
            if index.contains_key(current.key("abandoned").as_str()) {
                return Err(invalid("child exit was not confirmed"));
            }
            if selected.is_none() {
                if data != &bytes {
                    return Err(invalid("source did not begin with its admitted contract"));
                }
            } else if child::receipt(&dir, &current.key("wake")).await?.as_ref() != Some(data) {
                return Err(invalid("missing or inconsistent child wake"));
            }
            let admission: Admission = serde_json::from_slice(accepted)?;
            if admission.contract_cut != Some(first)
                || admission.contract_digest != digest(&bytes)
                || admission.intent_digest != digest(data)
            {
                return Err(invalid("child admission does not match original writer"));
            }
            let Some(terminal) = index.get(current.key("terminal").as_str()) else {
                return Err(invalid("child terminal receipt is still pending"));
            };
            let sealed: ParentTerminal = serde_json::from_slice(terminal)?;
            let (child_bytes, cut) = child::receipt_with_cut(&dir, &current.key("terminal"))
                .await?
                .ok_or_else(|| invalid("missing child terminal"))?;
            if sealed.child_cut != Some(cut)
                || serde_json::to_vec(&sealed.terminal)? != child_bytes
                || sealed.terminal.admission_digest != digest(accepted)
                || sealed.terminal.rank > 2
            {
                return Err(invalid("child terminal does not match parent receipt"));
            }
            sealed.terminal.verify_output(self).await?;
            let prior = selected
                .as_ref()
                .map_or(&original, |r: &Revival| &r.contract);
            if !subset(&current, prior) {
                return Err(invalid("revival exceeds prior authority"));
            }
            selected = Some(Revival {
                contract: current,
                remaining_ms: sealed.terminal.remaining_ms,
                time_limit_reminded: sealed.terminal.time_limit_reminded,
            });
        }
        selected.ok_or_else(|| invalid("no accepted child admission"))
    }

    pub(super) async fn admit(
        &self,
        contract: SubagentContract,
        wake: bool,
    ) -> io::Result<Admitted> {
        crate::session::storage::journal_v2::validate_id(&contract.child)?;
        if contract.parent == contract.child
            || contract.root != contract.parent
            || contract.schema_version != 1
            || contract.ceiling.permission_ceiling.is_none()
            || contract.depth == 0
            || contract.attempt.is_empty()
            || !matches!(contract.tier, 1 | 2)
            || contract.binding_ref != binding(&contract.model, &contract.runtime)
            || (contract.tier == 1
                && (wake
                    || contract.resumable
                    || contract.isolation
                    || contract.fork.is_some()
                    || contract.runtime != "native"
                    || contract.resume_from.is_some()))
        {
            return Err(invalid("invalid worker intent"));
        }
        let intent = serde_json::to_vec(&contract)?;
        let intent_digest = digest(&intent);
        self.write(&contract.key("intent"), intent.clone()).await?;
        let (writer, contract_digest, contract_cut) = if contract.tier == 2 {
            let info = contract.info();
            let for_dir = info.clone();
            #[cfg(test)]
            let home = persistence::effective_grok_home();
            #[cfg(not(test))]
            let home = crate::util::grok_home::grok_home();
            let dir = tokio::task::spawn_blocking(move || {
                persistence::ensure_owner_only_session_dir_in(&home, &for_dir)
            })
            .await
            .map_err(io::Error::other)??;
            let writer = JsonlStorageAdapter::with_explicit_session_dir(dir.clone());
            writer.open_writer(&info).await?;
            let (hash, cut) = if wake {
                let (bytes, cut) = child::contract(&dir).await?;
                let original: SubagentContract = serde_json::from_slice(&bytes)?;
                if !subset(&contract, &original)
                    || original.child != contract.child
                    || original.parent != contract.parent
                    || original.runtime != contract.runtime
                {
                    return Err(invalid("inconsistent wake contract"));
                }
                child::record(&dir, &contract.key("wake"), intent).await?;
                (digest(&bytes), cut)
            } else {
                let cut = child::create(&dir, intent, contract.fork.clone()).await?;
                (intent_digest.clone(), cut)
            };
            (Some(writer), hash, Some(cut))
        } else {
            (None, intent_digest.clone(), None)
        };
        let admission = Admission {
            contract_digest,
            intent_digest,
            contract_cut,
        };
        self.write(&contract.key("admitted"), serde_json::to_vec(&admission)?)
            .await?;
        Ok(Admitted {
            contract,
            admission,
            _writer: writer,
        })
    }
}

pub(super) fn subset(new: &SubagentContract, old: &SubagentContract) -> bool {
    let (Some(now), Some(then)) = (
        new.ceiling.permission_ceiling,
        old.ceiling.permission_ceiling,
    ) else {
        return false;
    };
    let depth_ok = if old.team_id.is_some() {
        new.depth == old.depth
    } else {
        new.depth >= old.depth
    };
    depth_ok
        && old
            .time_limit_ms
            .is_none_or(|limit| new.time_limit_ms.is_some_and(|next| next <= limit))
        && now.intersect(then) == now
        && xai_grok_subagent_resolution::intersect_capability_modes(
            new.ceiling.capability_mode,
            old.ceiling.capability_mode,
        ) == new.ceiling.capability_mode
        && new
            .allowed_tools
            .iter()
            .all(|id| old.allowed_tools.contains(id))
        && new.team_id == old.team_id
        && new.team_role == old.team_role
        && new.topology_mode == old.topology_mode
}

impl ShellCompletionData {
    pub(super) async fn admit(&self, contract: SubagentContract, wake: bool) -> io::Result<()> {
        #[cfg(test)]
        if self.parent_store.is_none() {
            // The isolated runner has no root store or coordinator settlement phase.
            return Ok(());
        }
        let store = self
            .parent_store
            .as_ref()
            .ok_or_else(|| invalid("missing parent writer"))?;
        let accepted = store.admit(contract, wake).await?;
        self.state.lock().admission = Some(accepted);
        Ok(())
    }
}

pub(super) fn binding(model: &str, runtime: &str) -> String {
    digest(format!("{runtime}\0{model}").as_bytes())
}

pub(super) fn task_digest(request: &SubagentRequest) -> String {
    digest(request.prompt.as_bytes())
}

#[async_trait::async_trait]
impl xai_grok_tools::util::spill::SpillStore for ParentStore {
    async fn publish(&self, bytes: Vec<u8>) -> io::Result<String> {
        // Terminal output belongs to the parent store independently of a
        // concurrent compact operation or the child's now-closed writer.
        let ticket = crate::session::compaction_config::CompactCancelGate::default().ticket();
        store_actor::publish_spill(&self.tx, bytes, ticket).await
    }

    async fn read(&self, reference: &str) -> io::Result<Vec<u8>> {
        store_actor::read_spill(&self.tx, reference).await
    }
}

struct SealOptions<'a> {
    remaining_ms: Option<u64>,
    time_limit_reminded: bool,
    abandoned: Option<&'a std::sync::atomic::AtomicBool>,
    cancel: Option<&'a tokio_util::sync::CancellationToken>,
}

impl ParentStore {
    pub(super) async fn render_group(&self, input: &str) -> io::Result<String> {
        Ok(self.render(&scrub(input)).await?.0)
    }

    async fn render(&self, input: &str) -> io::Result<(String, Option<String>)> {
        if input.len() <= LIMIT {
            return Ok((input.to_owned(), None));
        }
        let spill = xai_grok_tools::util::spill::SpillContext::new(Arc::new(self.clone()));
        let text = spill.render(input, LIMIT).await;
        let reference = spill
            .captured()
            .and_then(|output| output.reference)
            .ok_or_else(|| invalid("worker output publication unconfirmed"))?;
        Ok((text, Some(reference)))
    }

    #[cfg_attr(not(test), allow(dead_code))]
    async fn seal(
        &self,
        accepted: &Admitted,
        result: &mut SubagentResult,
        ending: Ending,
        remaining_ms: Option<u64>,
    ) -> io::Result<ParentTerminal> {
        self.seal_checked(
            accepted,
            result,
            ending,
            SealOptions {
                remaining_ms,
                time_limit_reminded: false,
                abandoned: None,
                cancel: None,
            },
        )
        .await
    }

    async fn seal_checked(
        &self,
        accepted: &Admitted,
        result: &mut SubagentResult,
        ending: Ending,
        opts: SealOptions<'_>,
    ) -> io::Result<ParentTerminal> {
        let SealOptions {
            remaining_ms,
            time_limit_reminded,
            abandoned,
            cancel,
        } = opts;
        let is_abandoned = || {
            abandoned.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire))
                || cancel.is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
        };
        if is_abandoned() {
            return Err(invalid("worker settlement abandoned"));
        }
        let contract = &accepted.contract;
        let id = contract.key("terminal");
        let output = scrub(&result.output);
        let error = result.error.as_deref().map(scrub);
        let text = if result.success {
            &output
        } else {
            error.as_ref().unwrap_or(&output)
        };
        let (preview, output_ref) = if let Some(token) = cancel {
            tokio::select! {
                biased;
                _ = token.cancelled() => return Err(invalid("worker settlement abandoned")),
                res = self.render(text) => res?,
            }
        } else {
            self.render(text).await?
        };
        if is_abandoned() {
            return Err(invalid("worker settlement abandoned"));
        }
        let terminal_preview = if result.success || error.is_none() {
            preview.clone()
        } else if let Some(token) = cancel {
            tokio::select! {
                biased;
                _ = token.cancelled() => return Err(invalid("worker settlement abandoned")),
                res = self.render(&output) => res?.0,
            }
        } else {
            self.render(&output).await?.0
        };
        let terminal = Terminal {
            admission_digest: digest(&serde_json::to_vec(&accepted.admission)?),
            rank: ending as u8,
            output_digest: digest(text.as_bytes()),
            output_ref,
            preview: terminal_preview,
            error: if result.success {
                None
            } else {
                error.map(|_| preview)
            },
            tokens: result.tokens_used,
            total_tokens: result.total_tokens_used,
            output_tokens: result.output_tokens_used,
            output_usage_incomplete: result.output_usage_incomplete,
            turns: result.turns,
            tool_calls: result.tool_calls,
            duration_ms: result.duration_ms,
            remaining_ms,
            time_limit_reminded,
        };
        if is_abandoned() {
            return Err(invalid("worker settlement abandoned"));
        }
        let child_cut = if contract.tier == 2 {
            let bytes = serde_json::to_vec(&terminal)?;
            let child_dir = contract.dir();
            let cut = if let Some(token) = cancel {
                tokio::select! {
                    biased;
                    _ = token.cancelled() => return Err(invalid("worker settlement abandoned")),
                    res = child::record(&child_dir, &id, bytes) => res?,
                }
            } else {
                child::record(&child_dir, &id, bytes).await?
            };
            Some(cut)
        } else {
            None
        };
        let receipt = ParentTerminal {
            child_cut,
            terminal,
        };
        let encoded = serde_json::to_vec(&receipt)?;
        if is_abandoned() {
            return Err(invalid("worker settlement abandoned"));
        }
        if let Some(token) = cancel {
            tokio::select! {
                biased;
                _ = token.cancelled() => return Err(invalid("worker settlement abandoned")),
                res = self.write(&id, encoded) => res?,
            }
        } else {
            self.write(&id, encoded).await?;
        }
        if is_abandoned() {
            return Err(invalid("worker settlement abandoned"));
        }
        result.output = Arc::from(receipt.terminal.preview.as_str());
        result.error.clone_from(&receipt.terminal.error);
        result.warnings = result.warnings.iter().map(|s| scrub(s)).collect();
        Ok(receipt)
    }
}

impl ShellCompletionData {
    pub(super) async fn settle(
        &self,
        request: &SubagentRequest,
        ending: Ending,
        result: &mut SubagentResult,
    ) -> io::Result<()> {
        self.worker_finished();
        let accepted = self.state.lock().admission.take();
        let Some(accepted) = accepted else {
            if result.success {
                return Err(invalid("worker completed without admission"));
            }
            return Ok(());
        };
        let store = self
            .parent_store
            .as_ref()
            .ok_or_else(|| invalid("parent owner unavailable"))?;
        let contract = &accepted.contract;
        if self.is_abandoned() || ending == Ending::Abandoned {
            let _ = store.write(&contract.key("abandoned"), b"3".to_vec()).await;
            return Err(invalid("worker settlement could not be confirmed"));
        }
        if contract.child != request.id
            || contract.parent != request.parent_session_id
            || contract.child != result.child_session_id
            || self
                .attempt_id
                .as_ref()
                .is_none_or(|id| id.to_string() != contract.attempt)
            || ending != Ending::from_result(result)
        {
            return Err(invalid("worker receipt identity or rank mismatch"));
        }
        let receipt = store
            .seal_checked(
                &accepted,
                result,
                ending,
                SealOptions {
                    remaining_ms: self.remaining_ms(),
                    time_limit_reminded: self.time_limit_reminded(),
                    abandoned: Some(&self.abandoned_flag),
                    cancel: Some(&self.settle_cancel),
                },
            )
            .await?;
        if self.is_abandoned() {
            return Err(invalid("worker settlement abandoned after seal"));
        }
        let id = contract.key("terminal");
        let (usage, metadata) = {
            let mut state = self.state.lock();
            state.sealed = true;
            state.resumable = contract.resumable;
            if !result.output.is_empty() {
                state.output_ref = Some(serde_json::to_string(&(&store.dir, &id))?);
            }
            (state.usage.take(), state.metadata.take())
        };
        if let Some((dir, gcs)) = metadata {
            let result = result.clone();
            let _ = tokio::task::spawn_blocking(move || {
                persist_subagent_completion(&dir, &result, &gcs)
            })
            .await;
        }
        if self.is_abandoned() {
            return Err(invalid("worker settlement abandoned before usage fold"));
        }
        if let Some(usage) = usage {
            let applied = attempt_runner::record_subagent_usage(
                self.parent_cmd_tx.as_ref(),
                usage.by_model,
                request.parent_prompt_id.clone(),
                usage.incomplete,
            )
            .await;
            if !applied && let Some(events) = &self.event_tx {
                handle_request::mark_child_usage_not_applied_with_fallback(
                    self.parent_cmd_tx.as_ref(),
                    events,
                    &contract.parent,
                    request.parent_prompt_id.clone(),
                )
                .await;
            }
        }
        if self.is_abandoned() {
            return Err(invalid("worker settlement abandoned before hook dispatch"));
        }
        if self
            .task_completed(result, ending as u8, &id, receipt.terminal.output_ref)
            .await
            && !self.is_abandoned()
            && let Err(error) = store.write(&contract.key("observed"), b"1".to_vec()).await
        {
            tracing::warn!(%error, "worker observer delivery needs reconciliation");
        }
        Ok(())
    }
}

pub(super) fn load_output(reference: &str) -> Option<Arc<str>> {
    let (dir, id): (PathBuf, String) = serde_json::from_str(reference).ok()?;
    let bytes = child::receipt_sync(&dir, &id).ok()??;
    let receipt: ParentTerminal = serde_json::from_slice(&bytes).ok()?;
    (receipt.terminal.preview.len() <= LIMIT).then(|| Arc::from(receipt.terminal.preview))
}

impl Terminal {
    async fn verify_output(&self, store: &ParentStore) -> io::Result<()> {
        let actual = if let Some(reference) = &self.output_ref {
            digest(&store_actor::read_spill(&store.tx, reference).await?)
        } else {
            digest(
                if self.rank == 0 {
                    &self.preview
                } else {
                    self.error.as_ref().unwrap_or(&self.preview)
                }
                .as_bytes(),
            )
        };
        if actual != self.output_digest
            || self.rank > 3
            || self.preview.len() > LIMIT
            || self.error.as_ref().is_some_and(|s| s.len() > LIMIT)
        {
            return Err(invalid("worker output does not match receipt"));
        }
        Ok(())
    }

    fn abandoned() -> Self {
        let message = "Worker session ended before confirming completion.".to_owned();
        Self {
            admission_digest: String::new(),
            rank: 3,
            output_digest: digest(message.as_bytes()),
            output_ref: None,
            preview: message.clone(),
            error: Some(message),
            tokens: 0,
            total_tokens: 0,
            output_tokens: 0,
            output_usage_incomplete: false,
            turns: 0,
            tool_calls: 0,
            duration_ms: 0,
            remaining_ms: None,
            time_limit_reminded: false,
        }
    }

    fn result(&self, contract: &SubagentContract) -> SubagentResult {
        SubagentResult {
            subagent_id: contract.child.clone(),
            child_session_id: contract.child.clone(),
            subagent_type: contract.subagent_type.clone(),
            success: self.rank == 0,
            cancelled: self.rank == 2,
            indeterminate: self.rank == 3,
            output: Arc::from(self.preview.as_str()),
            error: self.error.clone(),
            tool_calls: self.tool_calls,
            turns: self.turns,
            duration_ms: self.duration_ms,
            tokens_used: self.tokens,
            total_tokens_used: self.total_tokens,
            output_tokens_used: self.output_tokens,
            output_usage_incomplete: self.output_usage_incomplete,
            ..Default::default()
        }
    }
}

impl ParentStore {
    /// A worker that lost the reply after committing its terminal record
    /// never needs to be relaunched. Reconstruct the same parent receipt,
    /// with exactly the accepted child cut, and verify any output reference.
    async fn reconcile(
        &self,
        contract: &SubagentContract,
        intent: &[u8],
        index: &HashMap<&str, &Vec<u8>>,
    ) -> io::Result<Option<Terminal>> {
        let id = contract.key("terminal");
        let sealed = index.get(id.as_str());
        if index.contains_key(contract.key("abandoned").as_str()) {
            return Ok(None);
        }
        let Some(grant) = index.get(contract.key("admitted").as_str()) else {
            if sealed.is_some() {
                return Err(invalid("worker receipt lacks an admission"));
            }
            self.write(&contract.key("abandoned"), b"3".to_vec())
                .await?;
            return Ok(None);
        };
        let admission: Admission = serde_json::from_slice(grant)?;
        if admission.intent_digest != digest(intent) {
            return Err(invalid("recovered intent digest mismatch"));
        }
        let durable = match contract.tier {
            2 => {
                let dir = contract.dir();
                let (bytes, cut) = child::contract(&dir).await?;
                let first: SubagentContract = serde_json::from_slice(&bytes)?;
                if admission.contract_cut != Some(cut)
                    || admission.contract_digest != digest(&bytes)
                    || first.child != contract.child
                    || first.parent != contract.parent
                    || first.binding_ref != contract.binding_ref
                    || !subset(contract, &first)
                {
                    return Err(invalid("recovered child contract mismatch"));
                }
                if bytes != intent
                    && child::receipt(&dir, &contract.key("wake"))
                        .await?
                        .as_deref()
                        != Some(intent)
                {
                    return Err(invalid("recovered wake does not match admission"));
                }
                child::receipt_with_cut(&dir, &id).await?
            }
            1 if admission.contract_cut.is_none()
                && admission.contract_digest == admission.intent_digest =>
            {
                None
            }
            _ => return Err(invalid("invalid worker tier or admission")),
        };
        let receipt = match (durable, sealed) {
            (Some((body, cut)), _) => ParentTerminal {
                child_cut: Some(cut),
                terminal: serde_json::from_slice(&body)?,
            },
            (None, Some(bytes)) if contract.tier == 1 => serde_json::from_slice(bytes)?,
            (None, Some(_)) => return Err(invalid("parent terminal missing its child receipt")),
            (None, None) => {
                self.write(&contract.key("abandoned"), b"3".to_vec())
                    .await?;
                return Ok(None);
            }
        };
        if receipt.terminal.admission_digest != digest(grant)
            || receipt.child_cut.is_some() != (contract.tier == 2)
        {
            return Err(invalid("invalid recovered worker receipt"));
        }
        receipt.terminal.verify_output(self).await?;
        let payload = serde_json::to_vec(&receipt)?;
        match sealed {
            Some(old) if **old != payload => return Err(invalid("conflicting parent receipt")),
            None => self.write(&id, payload).await?,
            _ => {}
        }
        Ok(Some(receipt.terminal))
    }
}

/// Reconcile only accepted phases. In particular, opening an orphaned
/// contract is never permission to execute its prompt or repeat a tool.
pub(crate) async fn recover(
    parent: &SessionHandle,
    gateway: &GatewaySender,
    backend: &xai_grok_tools::implementations::grok_build::task::backend::ChannelBackend,
) -> io::Result<Vec<String>> {
    let store = ParentStore {
        tx: parent.persistence_tx.clone(),
        dir: persistence::session_dir(&parent.info),
    };
    let records = child::receipts(&store.dir).await?;
    let index = records
        .iter()
        .map(|(k, v)| (k.as_str(), v))
        .collect::<HashMap<_, _>>();
    let mut settled = Vec::new();
    let backend = backend.scoped_to_session(parent.info.id.0.clone());
    for (key, bytes) in &records {
        if !key.starts_with("worker/") || !key.ends_with("/intent") {
            continue;
        }
        let contract: SubagentContract = serde_json::from_slice(bytes)?;
        if contract.parent != parent.info.id.0.as_ref()
            || *key != contract.key("intent")
            || contract.root != contract.parent
            || !is_safe_task_id(&contract.child)
            || contract.schema_version != 1
        {
            return Err(invalid("invalid parent intent"));
        }
        let id = contract.key("terminal");
        // A v2 intent is authoritative, including an interrupted attempt. The
        // legacy metadata repair must not invent a second ending for this ID.
        settled.push(contract.child.clone());
        if index.contains_key(contract.key("presented").as_str())
            && index.contains_key(contract.key("observed").as_str())
        {
            continue;
        }
        if backend.inspect(&contract.child).await.is_some() {
            continue;
        }
        let t = match store.reconcile(&contract, bytes, &index).await? {
            Some(t) => t,
            None => {
                // D3: Keep Tier 1 and Tier 2 crash recovery consistent — once an attempt
                // was admitted or explicitly abandoned, emit one durable indeterminate
                // completion instead of silently dropping it or letting legacy meta.json
                // misclassify it as Cancelled.
                if !index.contains_key(contract.key("admitted").as_str())
                    && !index.contains_key(contract.key("abandoned").as_str())
                {
                    continue;
                }
                Terminal::abandoned()
            }
        };
        let result = t.result(&contract);
        if !index.contains_key(contract.key("observed").as_str())
            && lifecycle::replay_completed(
                &parent.cmd_tx,
                &contract,
                &result,
                t.rank,
                &id,
                t.output_ref.clone(),
            )
            .await
        {
            store
                .write(&contract.key("observed"), b"1".to_vec())
                .await?;
        }
        if !index.contains_key(contract.key("presented").as_str()) {
            let finish = SessionUpdate::SubagentFinished {
                subagent_id: contract.child.clone(),
                attempt_id: Some(contract.attempt.clone()),
                child_session_id: contract.child.clone(),
                status: result.status().to_owned(),
                error: result.error,
                tool_calls: t.tool_calls,
                turns: t.turns,
                duration_ms: t.duration_ms,
                tokens_used: t.tokens,
                output: result.success.then_some(t.preview),
                will_wake: false,
            };
            let meta_dir = store.dir.join("subagents").join(&contract.child);
            if let Some(meta) = running_orphan_meta(&meta_dir.join("meta.json"), &contract.parent)
                && meta.attempt_id.as_deref() == Some(&contract.attempt)
            {
                persist_running_meta_as_finish(&meta_dir, meta, &finish);
            }
            if super::spawn::emit_subagent_notification_durable(
                gateway,
                &contract.parent,
                finish,
                Some(&parent.cmd_tx),
            )
            .await
            {
                store
                    .write(&contract.key("presented"), b"1".to_vec())
                    .await?;
            }
        }
    }
    Ok(settled)
}

#[cfg(test)]
#[path = "admission_tests.rs"]
mod tests;
