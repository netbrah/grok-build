//! Native admission and request-only projection. Old marker files are consumed
//! without applying their historical rewrite to canonical conversation data.

use std::path::PathBuf;

use xai_grok_sampling_types::ConversationItem;
use xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement;

use crate::session::acp_session::SessionActor;

/// Legacy deferred projection marker. Never create a new one.
pub(crate) const PENDING_SWITCH_PROJECTION_FILE: &str = "pending_switch_projection";

// Tests that do not set this stay memory-only. Writing `session_dir` from a
// test actor would create `test-actor` under the user's grok home, and every
// parallel test shares that session id.
#[cfg(test)]
thread_local! {
    static PENDING_PROJECTION_DIR: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn set_pending_switch_projection_dir_for_test(dir: Option<PathBuf>) {
    PENDING_PROJECTION_DIR.with(|slot| *slot.borrow_mut() = dir);
}

fn pending_marker_path(actor: &SessionActor) -> Option<PathBuf> {
    #[cfg(test)]
    {
        let _ = actor;
        PENDING_PROJECTION_DIR.with(|slot| {
            slot.borrow()
                .as_ref()
                .map(|dir| dir.join(PENDING_SWITCH_PROJECTION_FILE))
        })
    }
    #[cfg(not(test))]
    {
        Some(
            crate::session::persistence::session_dir(&actor.session_info)
                .join(PENDING_SWITCH_PROJECTION_FILE),
        )
    }
}

impl SessionActor {
    pub(super) fn consume_legacy_switch_marker(&self) {
        if let Some(path) = pending_marker_path(self)
            && let Err(error) = std::fs::remove_file(path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(%error, "failed to remove legacy switch marker");
        }
    }
}

/// Non-secret replay target for the configured sampling row.
///
/// The row supplies the model, backend, and endpoint. The remaining nonempty
/// domain fields are labels of that same row. They are not credentials.
pub(crate) fn production_native_replay_domain(
    config: &xai_grok_sampling_types::SamplingConfig,
) -> Option<xai_grok_sampling_types::conversation::projection::NativeReplayDomain> {
    use xai_grok_sampling_types::ApiBackend;
    use xai_grok_sampling_types::conversation::projection::{
        NativeReplayDialect, NativeReplayDomain,
    };
    let root = config.base_url.trim_end_matches('/');
    if config.model.is_empty() || !(root.starts_with("http://") || root.starts_with("https://")) {
        return None;
    }
    let (dialect, suffix) = match config.api_backend {
        ApiBackend::Messages => (NativeReplayDialect::Messages, "/messages"),
        ApiBackend::Responses => (
            NativeReplayDialect::Responses(
                xai_grok_sampling_types::conversation::ResponsesReplayDialect::Codex,
            ),
            "/responses",
        ),
        ApiBackend::ChatCompletions | ApiBackend::GenerateContent | ApiBackend::Interactions => {
            return None;
        }
    };
    let domain = NativeReplayDomain {
        backend: config.api_backend.clone(),
        dialect,
        model: config.model.clone(),
        row: config.model.clone(),
        provider: "configured".into(),
        deployment: "configured".into(),
        deployment_revision: "1".into(),
        endpoint: format!("{root}{suffix}"),
        principal: "configured".into(),
    };
    Some(domain)
}

/// The Messages bridge pair the turn strip drops before the selector reads the
/// surface. One list for the primary turn and `current_row_native_history`.
pub(crate) const MESSAGES_BRIDGE_TOOL_NAMES: &[&str] = &["search_tool", "use_tool"];

/// Names to drop before `has_searchable_tools`. Empty unless the row is
/// Messages with the catalog search flag, which is the only row that strips
/// the bridge pair.
pub(crate) fn messages_bridge_strip_names(
    backend: &xai_grok_sampling_types::ApiBackend,
    supports_search_tool: bool,
) -> &'static [&'static str] {
    if *backend == xai_grok_sampling_types::ApiBackend::Messages && supports_search_tool {
        MESSAGES_BRIDGE_TOOL_NAMES
    } else {
        &[]
    }
}

/// Discovery that cannot be emitted raw on a Selected Messages encode —
/// client-kind `Call`/`Output` (ruling 4) or server-kind discovery whose raw
/// JSON fails round-trip / join validation (ruling 2) — demotes a Selected
/// decision to Inactive. Valid server-kind discovery stays eligible.
pub(crate) fn demote_selected_for_client_discovery(
    requirement: NativeHistoryRequirement,
    items: &[ConversationItem],
) -> NativeHistoryRequirement {
    if requirement != NativeHistoryRequirement::Selected {
        return requirement;
    }
    if xai_grok_sampling_types::conversation::has_non_raw_messages_discovery(items) {
        NativeHistoryRequirement::Inactive
    } else {
        requirement
    }
}

/// The post-strip vote on a declared tool surface, before the history demote
/// (n9, harness-lead ruling commitcomment-213908647). Every production site that
/// derives the native mode goes through [`vote_native_history`] and then
/// [`NativeModeVote::settle`], so the Messages bridge strip (ruling 1) and the
/// client-kind discovery demote (ruling 4) cannot drift between the primary
/// turn, `current_row_native_history`, the side call, compaction, and the idle
/// model switch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use = "a Selected vote must be settled against the history"]
pub(crate) struct NativeModeVote {
    requirement: NativeHistoryRequirement,
    needs_history: bool,
}

impl NativeModeVote {
    /// True when the vote is Selected and not forced by the projection harness,
    /// so the history must be read for the demote. Callers that fetch the
    /// history with an await skip that await when this is false.
    pub(crate) fn needs_history(self) -> bool {
        self.needs_history
    }

    /// The stored mode. A forced or non-Selected vote ignores `history`; an
    /// unforced Selected vote demotes on client-kind discovery.
    pub(crate) fn settle(self, history: &[ConversationItem]) -> NativeHistoryRequirement {
        if self.needs_history {
            demote_selected_for_client_discovery(self.requirement, history)
        } else {
            self.requirement
        }
    }
}

/// Vote the native mode over the post-strip surface of `declared`. A
/// `HISTORY_S3_TEST_REQUIREMENT` force is returned as forced and is never
/// demoted, as on the primary turn.
pub(crate) fn vote_native_history<T>(
    backend: &xai_grok_sampling_types::ApiBackend,
    supports_search_tool: bool,
    declared: &[T],
    name_of: impl Fn(&T) -> &str,
) -> NativeModeVote
where
    T: xai_grok_sampling_types::DeclaredToolSurface + Clone,
{
    let strip = messages_bridge_strip_names(backend, supports_search_tool);
    let has_searchable_tools = if strip.is_empty() {
        xai_grok_sampling_types::SearchAdmission::for_row(supports_search_tool, declared)
            .has_searchable_tools
    } else {
        let surface: Vec<T> = declared
            .iter()
            .filter(|tool| !strip.contains(&name_of(tool)))
            .cloned()
            .collect();
        xai_grok_sampling_types::SearchAdmission::for_row(supports_search_tool, &surface)
            .has_searchable_tools
    };
    let requirement =
        select_native_history(backend.clone(), supports_search_tool, has_searchable_tools);
    NativeModeVote {
        requirement,
        needs_history: requirement == NativeHistoryRequirement::Selected && !history_s3_forced(),
    }
}

/// Read the sole production mode. Crate-internal on purpose: tests drive the
/// Selected arm through the same private path rather than a post-build callback.
#[cfg(test)]
#[derive(Clone, Copy, Debug)]
pub(crate) enum NativeHistoryBeforeFinalize {
    /// Append a user item after the preparation is sealed, so the commit sees a race.
    AppendUser(&'static str),
    /// Make the in-memory checkpoint disagree with disk, so the commit is durable-stale.
    DivergeCheckpoint,
    /// Land the next generation on disk and leave the in-memory digest set.
    /// The commit then sees memory generation against disk generation with `digest Some`.
    LandTimedOutWrite,
    /// Rewrite `request.items` after the seal. A pure function of the request,
    /// so classing it as a race rebuilds the same body (R2-2, u3a).
    RewriteRequestItems,
    /// Append a client-kind Discovery item after the preparation is sealed,
    /// triggering a StaleHistoryRace retry whose post-race history would demote
    /// if the selector were re-run (kp-u4 B2 sticky-on-retry pin).
    AppendClientDiscovery,
}

#[cfg(test)]
thread_local! {
    pub(crate) static SWITCH_PROJECTION_ARM: std::cell::Cell<Option<&'static str>> =
        const { std::cell::Cell::new(None) };
}

/// kp-port-b n3: what one primary turn selected, the candidate list the
/// selector read, and the request tools after the Messages+sst strip.
#[cfg(test)]
#[derive(Clone, Debug)]
pub(crate) struct PrimaryNativeSelection {
    pub(crate) requirement: NativeHistoryRequirement,
    pub(crate) candidates: Vec<String>,
    pub(crate) request_tools: Vec<String>,
}

#[cfg(test)]
thread_local! {
    pub(crate) static PRIMARY_NATIVE_SELECTIONS: std::cell::RefCell<Vec<PrimaryNativeSelection>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// Replaces the primary turn's effective tool candidates, so a test can make
    /// them differ from the session's tool bridge.
    pub(crate) static PRIMARY_CANDIDATES_OVERRIDE: std::cell::RefCell<
        Option<Vec<xai_grok_sampling_types::ToolSpec>>,
    > = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
tokio::task_local! {
    pub(crate) static HISTORY_S3_TEST_REQUIREMENT: NativeHistoryRequirement;
    pub(crate) static HISTORY_S3_TEST_DOMAIN: xai_grok_sampling_types::conversation::native_search_history::NativeReplayDomain;
    /// One action per finalize attempt. A StaleHistory retry pops the next one.
    pub(crate) static NATIVE_HISTORY_BEFORE_FINALIZE: std::rc::Rc<
        std::cell::RefCell<std::collections::VecDeque<NativeHistoryBeforeFinalize>>,
    >;
    /// When set, the turn pushes `UpdateSamplingConfig` with the same model and
    /// backend and `supports_search_tool` false after the stored mode is captured
    /// and before the bound build (kp-u3 t4).
    pub(crate) static CLEAR_SST_BEFORE_BOUND_BUILD: ();
    /// Forces the primary turn's stored mode to `Selected` without setting
    /// `history_s3_forced()`, so step 3 (`SelectedImpliesAdmitted`) still fires
    /// on an unadmitted bound request (`kp-u3` `t2`, `n11`).
    pub(crate) static FORCE_STORED_SELECTED_FOR_UNADMITTED_CHECK: ();
}

#[cfg(test)]
thread_local! {
    pub(crate) static BOUND_BUILD_COUNT: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    pub(crate) static DEFECT_LOG_COUNT: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// `(stored mode passed into site 3, mode site 3 branched on)`.
    pub(crate) static SITE3_MODE_PAIRS: std::cell::RefCell<
        Vec<(NativeHistoryRequirement, NativeHistoryRequirement)>,
    > = const { std::cell::RefCell::new(Vec::new()) };
}

/// Site 3 and the stored per-turn mode are one value (apex-harness ruling 4).
#[cfg(test)]
pub(crate) fn observe_site3(stored: NativeHistoryRequirement, site3: NativeHistoryRequirement) {
    SITE3_MODE_PAIRS.with(|pairs| pairs.borrow_mut().push((stored, site3)));
    assert_eq!(stored, site3, "site 3 must read the stored per-turn mode");
}

/// Defect log for a native-history invariant break. Not a race, and not retried.
pub(crate) fn log_native_history_defect(message: &str) {
    tracing::error!("{message}");
    #[cfg(test)]
    DEFECT_LOG_COUNT.with(|count| count.set(count.get() + 1));
}

/// Per-row eligibility (r2, `switch_projection.rs:227-246@5b1fcd2d`):
/// `Selected` only for Messages with the catalog search flag and a non-empty
/// declared tool surface; every other row is `Inactive`. The xAI capability
/// field is not on the row, so this does not consult a base URL. Do not key
/// this decision off the model name.
pub(crate) fn row_native_history_eligible(
    backend: xai_grok_sampling_types::ApiBackend,
    supports_search_tool: bool,
    has_searchable_tools: bool,
) -> NativeHistoryRequirement {
    if backend == xai_grok_sampling_types::ApiBackend::Messages
        && supports_search_tool
        && has_searchable_tools
    {
        NativeHistoryRequirement::Selected
    } else {
        NativeHistoryRequirement::Inactive
    }
}

#[cfg(test)]
thread_local! {
    static ROW_SELECTOR_OPT_IN_DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Opts a test into the per-row selector. Production is pinned Inactive until
/// the cutover, so Selected is something a test asks for.
///
/// The opt-in is held per thread for the whole scope, not per task: a
/// session's actor work runs on spawned local tasks on the test's thread,
/// and a task-local would not reach them. `block_on_session` carries it into
/// its large-stack thread (`row_selector_opt_in_carry`).
#[cfg(test)]
pub(crate) struct RowSelectorOptIn;

#[cfg(test)]
pub(crate) static ROW_SELECTOR_OPT_IN: RowSelectorOptIn = RowSelectorOptIn;

#[cfg(test)]
pub(crate) struct RowSelectorOptInGuard(());

#[cfg(test)]
impl Drop for RowSelectorOptInGuard {
    fn drop(&mut self) {
        ROW_SELECTOR_OPT_IN_DEPTH.with(|depth| depth.set(depth.get() - 1));
    }
}

#[cfg(test)]
impl RowSelectorOptIn {
    pub(crate) fn enter(&'static self) -> RowSelectorOptInGuard {
        ROW_SELECTOR_OPT_IN_DEPTH.with(|depth| depth.set(depth.get() + 1));
        RowSelectorOptInGuard(())
    }

    pub(crate) fn sync_scope<R>(&'static self, _: (), f: impl FnOnce() -> R) -> R {
        let _guard = self.enter();
        f()
    }

    pub(crate) async fn scope<F: std::future::Future>(&'static self, _: (), f: F) -> F::Output {
        let _guard = self.enter();
        f.await
    }
}

/// Wraps a thread body so it inherits the spawning thread's opt-in.
#[cfg(test)]
pub(crate) fn row_selector_opt_in_carry(
    f: impl FnOnce() + Send + 'static,
) -> impl FnOnce() + Send + 'static {
    let opted_in = row_selector_opted_in();
    move || {
        let _guard = opted_in.then(|| ROW_SELECTOR_OPT_IN.enter());
        f()
    }
}

/// True only inside a test that opted into the per-row selector.
fn row_selector_opted_in() -> bool {
    #[cfg(test)]
    {
        ROW_SELECTOR_OPT_IN_DEPTH.with(|depth| depth.get() > 0)
    }
    #[cfg(not(test))]
    {
        false
    }
}

/// Production native-history decision. Pinned to `Inactive` on every row
/// until the cutover (harness-lead ruling 2 on #36: production must resolve
/// Inactive and match base behaviour). The per-row predicate is wired but
/// only answers when a test opts in with `ROW_SELECTOR_OPT_IN`;
/// `HISTORY_S3_TEST_REQUIREMENT`, when set, still wins.
pub(crate) fn select_native_history(
    backend: xai_grok_sampling_types::ApiBackend,
    supports_search_tool: bool,
    has_searchable_tools: bool,
) -> NativeHistoryRequirement {
    #[cfg(test)]
    if let Ok(requirement) = HISTORY_S3_TEST_REQUIREMENT.try_with(|requirement| *requirement) {
        return requirement;
    }
    if row_selector_opted_in() {
        return row_native_history_eligible(backend, supports_search_tool, has_searchable_tools);
    }
    let _ = (backend, supports_search_tool, has_searchable_tools);
    NativeHistoryRequirement::Inactive
}

/// The projection harness forced a mode. Demote and the Selected-implies-admitted
/// refusal do not rewrite that force: those tests select Selected over an
/// unadmitted request on purpose. Production turns and the kp-u3 backstop do not
/// set it (apex-harness ruling 1 step 4 skips the same task-local).
pub(crate) fn history_s3_forced() -> bool {
    #[cfg(test)]
    {
        HISTORY_S3_TEST_REQUIREMENT.try_with(|_| ()).is_ok()
    }
    #[cfg(not(test))]
    {
        false
    }
}

impl SessionActor {
    pub(super) async fn current_row_native_history(&self) -> NativeHistoryRequirement {
        // Production is pinned Inactive (harness-lead ruling 2 on #36), so it
        // does not read the row or the bridge here: no await is added on the
        // parent-message, interjection, tool-call, compaction or setup paths
        // that base ran without one. A test override still answers, and a test
        // that opts into the row selector reads the row below.
        if !row_selector_opted_in() {
            return select_native_history(
                xai_grok_sampling_types::ApiBackend::ChatCompletions,
                false,
                false,
            );
        }
        let Some(config) = self.chat_state_handle.get_sampling_config().await else {
            return NativeHistoryRequirement::Inactive;
        };
        // The bridge surface is the list these callers can see. An empty list
        // stays Inactive. The primary turn does not use this path: it stores
        // the bit from the tools it is about to send and reuses that stored
        // value across a StaleHistory retry.
        let declared_tools = if config.supports_search_tool {
            let tool_bridge = self.agent.borrow().tool_bridge().clone();
            tool_bridge.tool_definitions().await
        } else {
            Vec::new()
        };
        // Same post-strip surface and demote as the primary turn (n9).
        let vote = vote_native_history(
            &config.api_backend,
            config.supports_search_tool,
            &declared_tools,
            |tool| tool.function.name.as_str(),
        );
        self.settle_native_mode(vote).await
    }

    /// Settle a vote against the session form latch and actor history.
    /// A non-Selected or forced vote adds no lock or await.
    pub(super) async fn settle_native_mode(
        &self,
        vote: NativeModeVote,
    ) -> NativeHistoryRequirement {
        if !vote.needs_history() {
            return vote.settle(&[]);
        }
        // Ruling 8 / FormLatch `SelPred`: once an Inactive primary send carries
        // Discovery, the session stays Inactive until compaction clears the latch.
        if self.native_form_latch.lock().d2_sent_since_cut {
            return NativeHistoryRequirement::Inactive;
        }
        let items = self.chat_state_handle.get_conversation().await;
        vote.settle(&items)
    }

    /// Persist the current ruling-8/9/10/14 session form latch to `summary.json`.
    pub(super) fn persist_native_form_latch(&self) {
        let latch = *self.native_form_latch.lock();
        let _ = self
            .notifications
            .persistence_tx
            .send(crate::session::persistence::PersistenceMsg::NativeFormLatch(latch));
    }
}

/// Adapter for an explicitly captured entry whose build produced no native
/// preparation (the Inactive route, and every legacy-shaped request).
///
/// Absence of a preparation is never a mode decision: the caller keeps its own
/// captured entry and asks this adapter, which refuses only what is genuinely
/// inconsistent — a Selected caller with no preparation.
pub(crate) fn native_history_inactive_adapter(
    entry: &xai_chat_state::NativeHistoryEntry,
    preparation: Option<
        &xai_grok_sampling_types::conversation::native_search_history::NativeBoundPreparation,
    >,
) -> Result<(), xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable> {
    use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
    match (entry.requirement(), preparation) {
        (NativeHistoryRequirement::Inactive, _) => Ok(()),
        (NativeHistoryRequirement::Selected, None) => Err(NativeUnavailable::Incomplete),
        (NativeHistoryRequirement::Selected, Some(_)) => Ok(()),
    }
}

pub(crate) fn native_history_accounting_report(
    accounting: &xai_grok_sampling_types::conversation::native_search_history::NativeHistoryAccounting,
    site: &str,
) -> Result<String, xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable>
{
    use xai_grok_sampling_types::conversation::native_search_history::{
        NativeHistoryReason, NativeUnavailable,
    };
    if accounting.reasons.len() > 8 {
        return Err(NativeUnavailable::Capacity);
    }
    let reasons = accounting
        .reasons
        .iter()
        .map(|(reason, count)| {
            let label = match reason {
                NativeHistoryReason::Kept => "kept",
                NativeHistoryReason::Unqualified => "unqualified",
                NativeHistoryReason::MissingView => "missing_view",
                NativeHistoryReason::PriorDisposition => "prior_disposition",
                NativeHistoryReason::FBudget => "f_budget",
                NativeHistoryReason::Pending => "pending",
                NativeHistoryReason::Abandoned => "abandoned",
            };
            format!("{label}={count}")
        })
        .collect::<Vec<_>>()
        .join(",");
    let g = &accounting.groups;
    let m = &accounting.members;
    let aggregate = g.kept + g.demoted + g.stripped + g.omitted + g.pending;
    let report = format!(
        "Native history {site}: groups KEEP={} F={} strip={} omit={} pending={}; members KEEP={} F={} strip={} omit={} pending={}; reasons={reasons}; aggregate={aggregate}; rediscovery={}",
        g.kept,
        g.demoted,
        g.stripped,
        g.omitted,
        g.pending,
        m.kept,
        m.demoted,
        m.stripped,
        m.omitted,
        m.pending,
        accounting.rediscovery
    );
    if report.len() > 512 {
        return Err(NativeUnavailable::Capacity);
    }
    Ok(report)
}

impl SessionActor {
    pub(crate) fn publish_native_history_accounting(
        &self,
        accounting: &xai_grok_sampling_types::conversation::native_search_history::NativeHistoryAccounting,
        certificate: &xai_grok_sampling_types::conversation::native_search_history::NativeHistoryCommitCertificate,
        site: &str,
    ) -> Result<(), xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable>
    {
        let report = native_history_accounting_report(accounting, site)?;
        if !certificate.mark_reported_once() {
            return Ok(());
        }
        let update = agent_client_protocol::SessionUpdate::AgentMessageChunk(
            agent_client_protocol::ContentChunk::new(agent_client_protocol::ContentBlock::Text(
                agent_client_protocol::TextContent::new(report.clone()),
            )),
        );
        let metadata = serde_json::json!({"nativeHistoryAccounting": {
            "site":site, "summary":report, "generation":certificate.acknowledgement().generation(),
            "reasons":accounting.reasons.len(), "rediscovery":accounting.rediscovery,
        }})
        .as_object()
        .cloned();
        self.emit_transient_notification(
            agent_client_protocol::SessionNotification::new(self.session_info.id.clone(), update)
                .meta(metadata),
        );
        Ok(())
    }
}
