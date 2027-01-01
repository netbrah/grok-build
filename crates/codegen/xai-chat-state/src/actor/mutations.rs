//! Mutation handlers for the ChatStateActor.

use std::collections::HashMap;

use xai_grok_sampling_types::{
    ContentPart, ConversationItem, DanglingToolCallReason, dedup_duplicate_tool_results,
    repair_dangling_tool_calls_stamped, synthetic_dangling_result_text,
};

use super::ChatStateActor;
use super::request_builder::HARD_CLEAR_PLACEHOLDER;
use crate::events::ChatStateEvent;
use crate::types::ChatStateSnapshot;

/// Static string label for tracing on `ConversationItem` (avoids pulling
/// the `Role` enum into the format string).
fn item_kind_str(item: &ConversationItem) -> &'static str {
    match item {
        ConversationItem::System(_) => "system",
        ConversationItem::User(_) => "user",
        ConversationItem::Assistant(_) => "assistant",
        ConversationItem::ToolResult(_) => "tool_result",
        ConversationItem::BackendToolCall(_) => "backend_tool_call",
        ConversationItem::Reasoning(_) => "reasoning",
        // The serde tag spelled exactly as `chat_history.jsonl` writes it, so a log
        // line and the on-disk row agree. This is the only operator-visible trace of
        // the strip / repair / projection rewrites, so a kept or stripped pair must
        // be attributable here (A-26).
        ConversationItem::Discovery { .. } => "discovery",
    }
}

/// What [`ChatStateActor::write_native_cancel`] did with the repaired ids.
#[derive(Debug, PartialEq)]
pub(super) enum NativeCancelQueued {
    /// The gate, an unavailable native history or a missing checkpoint held them back.
    Held,
    /// Evaluated against an available checkpoint: nothing to cancel.
    NoTarget,
    /// A cancel transition (k) was queued that cancels exactly these ids.
    Queued(Vec<String>),
}

/// Derived-state matrix for in-place history rewrites: each kind picks turn-capture
/// handling and persistence flavor here. Item-count-changing rewrites use
/// [`ChatStateActor::replace_conversation`], which also reseeds token totals.
/// How a strip-flavor rewrite reaches disk (kp-wedge item 6).
pub(super) enum StripAck {
    /// No settling storage: memory already took the strip and the strip-flavor replace was
    /// sent; this is its disk ack.
    Disk(tokio::sync::oneshot::Receiver<std::io::Result<()>>),
    /// No settling storage with an active content latch (G3-L1a): defer mutating memory and
    /// writing the strip until the `Unknown` sidecar promotion is durably persisted.
    PendingLatchPersist {
        candidate: Vec<ConversationItem>,
        snapshots_capture: bool,
    },
    /// No settling storage with `reload_after_reject == true`: refuse in-place strip/switch
    /// before mutating memory or disk because an unread content-latch sidecar may sit on disk.
    RefusedReloadPending,
    /// A settling storage: the strip waits as the rewrite intent; memory takes it only when
    /// `settle_native_rewrite` reports it landed.
    Settle,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum HistoryRewrite {
    /// Dedup / dangling-tool-call repair: may add or remove items ahead of
    /// an active capture's boundary → snapshot + rebase. Token totals
    /// untouched.
    IntegrityRepair,
    /// Old tool-result hard-clear: content shrinks, item count and ordering
    /// unchanged → capture offsets stay valid. Token totals untouched.
    RetainedPrune,
    /// Server-confirmed image strip: parts replaced in place
    /// (`strip_images_by_url`'s invariant), token totals untouched so the
    /// provider-reported total survives. Backup-gated, disk-acked persist.
    ImageStrip,
    /// Server-confirmed model-bound strip: `Reasoning` + `BackendToolCall`
    /// items dropped (XSWITCH-1, apex-ayl.58 — the persisted form of
    /// `ConversationRequest::strip_model_bound_state`). Item count shrinks
    /// ahead of the active capture's boundary → snapshot + rebase. Token
    /// totals are not reseeded: the stripped retry's provider-reported usage
    /// re-anchors them within the same turn (a `Failed` terminal leaves a
    /// transient overestimate, corrected on the next response). Backup-gated,
    /// disk-acked persist, same seam as `ImageStrip`.
    ModelBoundStrip,
    /// Switch-time projection (XW-PROJECT-1, apex-ayl.71): the stored history is
    /// re-projected for the new model's wire boundary (`project_switch_history`,
    /// xai-grok-sampling-types) — foreign reasoning re-keyed/stripped, backend
    /// calls co-projected or dropped with their results. Item count can shrink
    /// ahead of the active capture's boundary → snapshot + rebase. Token totals
    /// are not reseeded: the first response on the new model re-anchors them with
    /// provider-reported usage (a stale-high estimate can only trigger compaction
    /// early). Backup-gated, disk-acked persist, same seam as `ModelBoundStrip`.
    SwitchProjection,
}

/// Parsed-equivalence diff count between a stored and a projected history
/// (`ConversationItem` has no `PartialEq`; the JSON round-trip is the
/// corpus's own verification standard). A length mismatch counts the larger
/// size as changed.
fn projection_changed_count(
    stored: &[ConversationItem],
    projected: &[ConversationItem],
) -> usize {
    if stored.len() != projected.len() {
        return stored.len().max(projected.len());
    }
    stored
        .iter()
        .zip(projected.iter())
        .filter(|(a, b)| {
            serde_json::to_value(a).unwrap_or(serde_json::Value::Null)
                != serde_json::to_value(b).unwrap_or(serde_json::Value::Null)
        })
        .count()
}

// Test-only: fails the step that installs an acknowledged capture write (kp-fu-a, n17) with this
// reason, once. The persistence stub always acknowledges, and the real failures (a capacity
// overflow, a conflicting or invalid pending record) cannot be provoked through the handle.
#[cfg(test)]
thread_local! {
    pub(super) static FAIL_AFTER_CAPTURE_ACK: std::cell::Cell<
        Option<xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable>,
    > = const { std::cell::Cell::new(None) };
}

impl ChatStateActor {
    /// Only unknown-outcome failures (`Indeterminate`) may clear `unavailable` after a
    /// FIFO-barriered re-read (owner policy: clear only unknown outcomes; known-bad states like
    /// pre-publish `Persistence`, `Capacity`, `InvalidReference`, `Fidelity`, `StaleHistory` stay
    /// closed). Post-publish storage I/O failures in `jsonl/mod.rs` map to `Indeterminate`.
    pub(super) fn is_clearable_io_reason(
        reason: xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
    ) -> bool {
        use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
        matches!(reason, NativeUnavailable::Indeterminate)
    }

    /// Install a disk-confirmed checkpoint and raise the monotonic confirmed generation floor.
    pub(super) fn install_native_checkpoint(
        &mut self,
        checkpoint: Option<std::sync::Arc<crate::persistence::native::NativeCheckpoint>>,
    ) {
        if let Some(cp) = &checkpoint {
            self.state.native.confirmed_generation = self
                .state
                .native
                .confirmed_generation
                .max(cp.record.generation);
        }
        self.state.native.checkpoint = checkpoint;
    }

    /// Latch a known-bad (non-clearable) unavailable state. Preserves an earlier known-bad
    /// reason if one is already set, upgrades a clearable latch to known-bad, and optionally
    /// schedules a disk reload (which syncs disk without ever clearing `unavailable`).
    pub(super) fn fail_native_known_bad(
        &mut self,
        reason: xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
        needs_reload: bool,
    ) {
        self.fail_native_known_bad_with_cause(reason, needs_reload, None);
    }

    /// Latch a known-bad native-history failure while recording any concrete turn/response cause
    /// for `Content`-class reasons. Never downgrades an earlier known-bad `Content` reason to a
    /// `DiskRelation` reason, and upgrades an earlier `DiskRelation` latch if a `Content` failure
    /// (e.g. `Capacity` overflow) occurs while latched.
    pub(super) fn fail_native_known_bad_with_cause(
        &mut self,
        reason: xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
        needs_reload: bool,
        cause: Option<crate::persistence::native::NativeContentLatchCause>,
    ) {
        self.fail_native_known_bad_with_options(reason, needs_reload, cause, false, None, true);
    }

    fn record_content_latch_cause_only(
        &mut self,
        reason: xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
        cause: Option<crate::persistence::native::NativeContentLatchCause>,
        unchecked_response: bool,
        prior_codex_digests: Option<std::collections::BTreeSet<String>>,
        mark_dirty: bool,
    ) {
        use super::ManualCompactRecoveryClass;
        use crate::persistence::native::NativeContentLatchState;
        let incoming_class = Self::manual_compact_recovery_class(reason);
        if incoming_class == ManualCompactRecoveryClass::Content || unchecked_response {
            let valid_cause = cause.filter(|c| {
                !(incoming_class == ManualCompactRecoveryClass::Content
                    && matches!(
                        reason,
                        xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::Capacity
                            | xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::UnsupportedVersion
                    ))
                    && !c.request.is_empty()
                    && !c.item_digests.is_empty()
            });
            match (&mut self.state.native.content_latch, valid_cause) {
                (NativeContentLatchState::Unknown, _) => {}
                (state @ NativeContentLatchState::None, Some(c)) => {
                    Self::record_prior_codex_digests_for_cause(
                        &mut self.state.native.content_latch_prior_codex_digests,
                        &c,
                        prior_codex_digests,
                    );
                    *state = NativeContentLatchState::Causes(vec![c]);
                }
                (NativeContentLatchState::Causes(causes), Some(c)) => {
                    Self::record_prior_codex_digests_for_cause(
                        &mut self.state.native.content_latch_prior_codex_digests,
                        &c,
                        prior_codex_digests,
                    );
                    if !causes.contains(&c) {
                        causes.push(c);
                    }
                }
                (state, _) => {
                    *state = NativeContentLatchState::Unknown;
                    self.state.native.content_latch_prior_codex_digests.clear();
                }
            }
            if mark_dirty {
                self.state.native.persisted_content_latch_dirty = true;
            }
        }
    }

    pub(super) fn fail_native_known_bad_with_options(
        &mut self,
        reason: xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
        needs_reload: bool,
        cause: Option<crate::persistence::native::NativeContentLatchCause>,
        unchecked_response: bool,
        prior_codex_digests: Option<std::collections::BTreeSet<String>>,
        mark_dirty: bool,
    ) {
        use super::ManualCompactRecoveryClass;
        let incoming_class = Self::manual_compact_recovery_class(reason);
        let should_replace_reason = match self.state.native.unavailable {
            None => true,
            Some(_) if self.state.native.unavailable_clearable => true,
            Some(existing) => {
                Self::manual_compact_recovery_class(existing)
                    == ManualCompactRecoveryClass::DiskRelation
                    && incoming_class == ManualCompactRecoveryClass::Content
            }
        };
        if should_replace_reason {
            self.state.native.unavailable = Some(reason);
        }
        self.record_content_latch_cause_only(
            reason,
            cause,
            unchecked_response,
            prior_codex_digests,
            mark_dirty,
        );
        self.state.native.unavailable_clearable = false;
        self.state.native.unavailable_epoch =
            self.state.native.unavailable_epoch.saturating_add(1);
        self.state.native.reload_after_reject |= needs_reload;
    }

    /// Latch (or preserve) a clearable `Indeterminate` while recording an unchecked-response cause
    /// (or `Unknown` when no cause can be built) into `content_latch` (G3-L2).
    ///
    /// Never turns a non-clearable / known-bad latch back into a clearable one, and never marks a
    /// non-`Indeterminate` reason as clearable.
    pub(super) fn fail_native_clearable_with_cause_and_prior(
        &mut self,
        reason: xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
        needs_reload: bool,
        cause: Option<crate::persistence::native::NativeContentLatchCause>,
        unchecked_response: bool,
        prior_codex_digests: Option<std::collections::BTreeSet<String>>,
        mark_dirty: bool,
    ) {
        let known_bad_active =
            self.state.native.unavailable.is_some() && !self.state.native.unavailable_clearable;
        if known_bad_active || !Self::is_clearable_io_reason(reason) {
            self.fail_native_known_bad_with_options(
                reason,
                needs_reload,
                cause,
                unchecked_response,
                prior_codex_digests,
                mark_dirty,
            );
            return;
        }
        self.state.native.unavailable = Some(reason);
        self.state.native.unavailable_clearable = true;
        self.record_content_latch_cause_only(
            reason,
            cause,
            unchecked_response,
            prior_codex_digests,
            mark_dirty,
        );
        self.state.native.unavailable_epoch =
            self.state.native.unavailable_epoch.saturating_add(1);
        self.state.native.reload_after_reject |= needs_reload;
    }

    fn record_prior_codex_digests_for_cause(
        map: &mut std::collections::BTreeMap<
            (String, u64, u64),
            std::collections::BTreeSet<String>,
        >,
        cause: &crate::persistence::native::NativeContentLatchCause,
        prior_codex_digests: Option<std::collections::BTreeSet<String>>,
    ) {
        let key = (cause.request.clone(), cause.lease, cause.turn);
        let Some(prior) = prior_codex_digests else {
            // Unprovable order is monotonic: explicitly pin this key to the empty set so a later
            // call for the same `(request, lease, turn)` cannot widen it back to non-empty.
            map.entry(key)
                .and_modify(|existing| existing.clear())
                .or_default();
            return;
        };
        let filtered: std::collections::BTreeSet<String> = prior
            .into_iter()
            .filter(|d| !d.is_empty() && !cause.item_digests.contains(d))
            .collect();
        map.entry(key)
            .and_modify(|existing| existing.retain(|d| filtered.contains(d)))
            .or_insert(filtered);
    }

    /// Snapshot the SHA-256 `history_boundary` digests of every `BackendToolKind::CodexRawInput`
    /// item already present in `self.state.conversation` BEFORE a new capture lease's turn runs.
    /// Returns an empty set if any item cannot be hashed (fail closed).
    pub(super) fn snapshot_prior_codex_raw_digests(&self) -> std::collections::BTreeSet<String> {
        use crate::persistence::native::history_boundary;
        let mut digests = std::collections::BTreeSet::new();
        for item in &self.state.conversation {
            if let ConversationItem::BackendToolCall(backend) = item
                && matches!(
                    &backend.kind,
                    xai_grok_sampling_types::BackendToolKind::CodexRawInput(_)
                )
            {
                let Ok(boundary) = history_boundary(std::slice::from_ref(item)) else {
                    return std::collections::BTreeSet::new();
                };
                digests.insert(boundary.digest);
            }
        }
        digests
    }

    /// Build a `NativeContentLatchCause` from a capture lease and its attempts regardless of
    /// `reason`'s recovery class (used both for `Content` failures and for N2 relation-masked
    /// `capture_build` failures whose response content was never verified). Returns `None` if the
    /// request id or ordinary item digests are empty (fail closed -> `Unknown`).
    pub(super) fn build_unchecked_response_cause(
        lease: &xai_grok_sampling_types::conversation::native_search_history::NativeCaptureLease,
        attempts: &[std::sync::Arc<
            xai_grok_sampling_types::conversation::native_search_history::NativeAttemptEvidence,
        >],
    ) -> Option<crate::persistence::native::NativeContentLatchCause> {
        if lease.request().is_empty() {
            return None;
        }
        let mut item_digests = std::collections::BTreeSet::new();
        let mut call_ids = std::collections::BTreeSet::new();
        for attempt in attempts {
            for digest in &attempt.view_digests {
                if !digest.is_empty() {
                    item_digests.insert(digest.clone());
                }
            }
            for block in &attempt.blocks {
                if let Ok(raw) = serde_json::from_str::<serde_json::Value>(&block.raw) {
                    if let Ok(item) =
                        xai_grok_sampling_types::tool_search::ToolSearchItem::from_wire(raw.clone())
                        && let Some(id) = item.call_id()
                        && !id.is_empty()
                    {
                        call_ids.insert(id.to_owned());
                    }
                    let block_type = raw.get("type").and_then(serde_json::Value::as_str);
                    if matches!(block_type, Some("tool_use" | "server_tool_use"))
                        && let Some(id) = raw.get("id").and_then(serde_json::Value::as_str)
                        && !id.is_empty()
                    {
                        call_ids.insert(id.to_owned());
                    }
                    if let Some(id) = raw.get("tool_use_id").and_then(serde_json::Value::as_str)
                        && !id.is_empty()
                    {
                        call_ids.insert(id.to_owned());
                    }
                    if let Some(id) = raw.get("call_id").and_then(serde_json::Value::as_str)
                        && !id.is_empty()
                    {
                        call_ids.insert(id.to_owned());
                    }
                }
            }
        }
        if item_digests.is_empty() {
            return None;
        }
        Some(crate::persistence::native::NativeContentLatchCause {
            request: lease.request().to_owned(),
            lease: lease.ordinal(),
            turn: lease.turn(),
            item_digests,
            call_ids,
        })
    }

    /// Build a concrete turn/response cause from a capture lease and its attempt slice for
    /// turn-scoped `Content`-class failures. Returns `None` for non-content reasons, store-wide
    /// limits (`Capacity`, `UnsupportedVersion`), empty request ids, or attempts without ordinary
    /// item digests (fail closed).
    pub(super) fn build_content_latch_cause(
        reason: xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
        lease: &xai_grok_sampling_types::conversation::native_search_history::NativeCaptureLease,
        attempts: &[std::sync::Arc<
            xai_grok_sampling_types::conversation::native_search_history::NativeAttemptEvidence,
        >],
    ) -> Option<crate::persistence::native::NativeContentLatchCause> {
        use super::ManualCompactRecoveryClass;
        use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
        if Self::manual_compact_recovery_class(reason) != ManualCompactRecoveryClass::Content
            || matches!(
                reason,
                NativeUnavailable::Capacity | NativeUnavailable::UnsupportedVersion
            )
        {
            return None;
        }
        Self::build_unchecked_response_cause(lease, attempts)
    }

    pub(super) fn build_content_latch_cause_from_digests(
        &self,
        reason: xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
        lease: &xai_grok_sampling_types::conversation::native_search_history::NativeCaptureLease,
        digests: &[String],
    ) -> Option<crate::persistence::native::NativeContentLatchCause> {
        use super::ManualCompactRecoveryClass;
        use crate::persistence::native::history_boundary;
        use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
        if Self::manual_compact_recovery_class(reason) != ManualCompactRecoveryClass::Content
            || matches!(
                reason,
                NativeUnavailable::Capacity | NativeUnavailable::UnsupportedVersion
            )
            || lease.request().is_empty()
        {
            return None;
        }
        let item_digests: std::collections::BTreeSet<String> = digests
            .iter()
            .filter(|d| !d.is_empty())
            .cloned()
            .collect();
        if item_digests.is_empty() {
            return None;
        }
        let mut call_ids = std::collections::BTreeSet::new();
        for item in &self.state.conversation {
            let Ok(boundary) = history_boundary(std::slice::from_ref(item)) else {
                continue;
            };
            if !item_digests.contains(&boundary.digest) {
                continue;
            }
            match item {
                ConversationItem::Discovery { item } => {
                    if let Some(id) = item.call_id()
                        && !id.is_empty()
                    {
                        call_ids.insert(id.to_owned());
                    }
                }
                ConversationItem::Assistant(assistant) => {
                    for call in &assistant.tool_calls {
                        if !call.id.is_empty() {
                            call_ids.insert(call.id.to_string());
                        }
                    }
                }
                ConversationItem::ToolResult(result) => {
                    if !result.tool_call_id.is_empty() {
                        call_ids.insert(result.tool_call_id.clone());
                    }
                }
                ConversationItem::System(_)
                | ConversationItem::User(_)
                | ConversationItem::BackendToolCall(_)
                | ConversationItem::Reasoning(_) => {}
            }
        }
        if let Some(checkpoint) = &self.state.native.checkpoint {
            let req = lease.request();
            for group in &checkpoint.ledger.groups {
                if group.members.iter().any(|m| m.producing_binding == req)
                    && let Some(id) = group.validated_join.as_deref()
                    && !id.is_empty()
                {
                    call_ids.insert(id.to_owned());
                }
            }
            for waiting in &checkpoint.ledger.lifecycle.waiting_clients {
                if waiting.source.producing_binding == req && !waiting.client_id.is_empty() {
                    call_ids.insert(waiting.client_id.clone());
                }
            }
        }
        Some(crate::persistence::native::NativeContentLatchCause {
            request: lease.request().to_owned(),
            lease: lease.ordinal(),
            turn: lease.turn(),
            item_digests,
            call_ids,
        })
    }

    fn has_active_content_latch(&self) -> bool {
        !matches!(
            self.state.native.content_latch,
            crate::persistence::native::NativeContentLatchState::None
        ) || self.state.native.persisted_content_latch_dirty
            || self.state.native.unavailable.is_some_and(|reason| {
                Self::manual_compact_recovery_class(reason)
                    == super::ManualCompactRecoveryClass::Content
            })
    }

    /// Promote recorded `Content` latch causes to `Unknown` when a non-compaction rewrite
    /// mutates conversation items in place (e.g. `SwitchProjection`, `ImageStrip`,
    /// `ModelBoundStrip`), because mutated items no longer match the original `history_boundary`
    /// digests recorded at latch.
    pub(super) fn invalidate_content_latch_digests_on_inplace_mutation(&mut self) {
        use crate::persistence::native::NativeContentLatchState;
        match self.state.native.content_latch {
            NativeContentLatchState::Causes(_) => {
                self.state.native.content_latch = NativeContentLatchState::Unknown;
                self.state.native.content_latch_prior_codex_digests.clear();
                self.state.native.unavailable_clearable = false;
                self.state.native.persisted_content_latch_dirty = true;
            }
            NativeContentLatchState::Unknown => {
                let was_clearable = self.state.native.unavailable_clearable;
                self.state.native.unavailable_clearable = false;
                if was_clearable || !self.state.native.persisted_content_latch_present {
                    self.state.native.persisted_content_latch_dirty = true;
                }
            }
            NativeContentLatchState::None
            | NativeContentLatchState::ClearableCauses(_)
            | NativeContentLatchState::ClearableUnknown => {
                if self.state.native.unavailable.is_some_and(|reason| {
                    Self::manual_compact_recovery_class(reason)
                        == super::ManualCompactRecoveryClass::Content
                }) {
                    let was_clearable = self.state.native.unavailable_clearable;
                    self.state.native.content_latch = NativeContentLatchState::Unknown;
                    self.state.native.content_latch_prior_codex_digests.clear();
                    self.state.native.unavailable_clearable = false;
                    if was_clearable || !self.state.native.persisted_content_latch_present {
                        self.state.native.persisted_content_latch_dirty = true;
                    }
                }
            }
        }
    }

    /// Formal G3-L1a: promote any active content latch to non-clearable `Unknown` and durably
    /// persist the sidecar BEFORE an in-place rewrite (`image_strip`, `switch_projection`,
    /// `model_bound_strip`) mutates conversation items. If sidecar persistence fails, roll back
    /// the in-memory promotion so a refused rewrite neither destroys `Causes` / clearability nor
    /// leaves `persisted_content_latch_dirty = true` to poison disk on the next command.
    async fn try_invalidate_content_latch_for_inplace_mutation(
        &mut self,
        site: &'static str,
    ) -> Result<(), xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable>
    {
        if !self.has_active_content_latch() {
            return Ok(());
        }
        let prev_latch = self.state.native.content_latch.clone();
        let prev_prior = self.state.native.content_latch_prior_codex_digests.clone();
        let prev_clearable = self.state.native.unavailable_clearable;
        let prev_dirty = self.state.native.persisted_content_latch_dirty;
        self.invalidate_content_latch_digests_on_inplace_mutation();
        if let Err(reason) = self.try_persist_native_content_latch_if_needed(site).await {
            self.state.native.content_latch = prev_latch;
            self.state.native.content_latch_prior_codex_digests = prev_prior;
            self.state.native.unavailable_clearable = prev_clearable;
            self.state.native.persisted_content_latch_dirty = prev_dirty;
            self.record_native_refusal(
                site,
                "content_latch_persist_refused_rewrite",
                Some(reason),
            );
            return Err(reason);
        }
        Ok(())
    }

    /// Snapshot the current in-memory content latch (including N2 relation-masked unchecked
    /// response latches and G3-L2 clearable `Indeterminate` latches) for durable sidecar
    /// persistence. Returns `None` for clean states or pure `DiskRelation` latches with
    /// `content_latch == None`.
    pub(super) fn snapshot_persisted_native_content_latch(
        &self,
    ) -> Option<crate::persistence::native::NativePersistedContentLatch> {
        use super::ManualCompactRecoveryClass;
        use crate::persistence::native::{
            NATIVE_CONTENT_LATCH_SCHEMA_VERSION, NativeContentLatchState,
            NativePersistedContentLatch, NativePersistedPriorCodexDigests,
        };
        let reason = self.state.native.unavailable?;
        let is_content_class =
            Self::manual_compact_recovery_class(reason) == ManualCompactRecoveryClass::Content;
        let has_content_latch = !matches!(
            self.state.native.content_latch,
            NativeContentLatchState::None
        );
        if !is_content_class && !has_content_latch {
            return None;
        }
        let persist_clearable =
            self.state.native.unavailable_clearable && Self::is_clearable_io_reason(reason);
        let state = match (&self.state.native.content_latch, persist_clearable) {
            (NativeContentLatchState::Causes(causes), true) => {
                NativeContentLatchState::ClearableCauses(causes.clone())
            }
            (NativeContentLatchState::Causes(causes), false) => {
                NativeContentLatchState::Causes(causes.clone())
            }
            (_, true) => NativeContentLatchState::ClearableUnknown,
            (_, false) => NativeContentLatchState::Unknown,
        };
        let prior_codex_digests = if matches!(
            state,
            NativeContentLatchState::Causes(_) | NativeContentLatchState::ClearableCauses(_)
        ) {
            self.state
                .native
                .content_latch_prior_codex_digests
                .iter()
                .map(|((request, lease, turn), digests)| NativePersistedPriorCodexDigests {
                    request: request.clone(),
                    lease: *lease,
                    turn: *turn,
                    digests: digests.clone(),
                })
                .collect()
        } else {
            Vec::new()
        };
        Some(NativePersistedContentLatch {
            schema_version: NATIVE_CONTENT_LATCH_SCHEMA_VERSION,
            lineage: self.state.native.lineage.clone(),
            reason,
            state,
            prior_codex_digests,
        })
    }

    /// Flush any dirty content-latch state durably to disk and await acknowledgement, returning
    /// whether persistence succeeded.
    pub(super) async fn try_persist_native_content_latch_if_needed(
        &mut self,
        site: &'static str,
    ) -> Result<(), xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable>
    {
        use crate::persistence::native::NativeContentLatchState;
        use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
        if !self.state.native.persisted_content_latch_dirty {
            return Ok(());
        }
        for attempt in 0..2 {
            let Some(snapshot) = self.snapshot_persisted_native_content_latch() else {
                self.state.native.persisted_content_latch_dirty = false;
                return Ok(());
            };
            let limit = self.native_timeouts().capture_write;
            let started = tokio::time::Instant::now();
            let reply = self
                .persistence
                .persist_native_content_latch_and_ack(Some(snapshot));
            let result = tokio::time::timeout(limit, reply).await;
            if result.is_err() {
                self.record_native_timeout(site, limit, started);
            }
            match result {
                Ok(Ok(Ok(()))) => {
                    self.state.native.persisted_content_latch_dirty = false;
                    self.state.native.persisted_content_latch_present = true;
                    return Ok(());
                }
                Ok(Ok(Err(NativeUnavailable::Capacity)))
                    if attempt == 0
                        && !matches!(
                            self.state.native.content_latch,
                            NativeContentLatchState::Unknown
                        ) =>
                {
                    // Serialized causes / prior_codex_digests exceeded NATIVE_CONTROL_BYTES: fail
                    // closed by promoting to compact non-clearable `Unknown` and retrying durable
                    // persistence so a restart never boots unlatched.
                    self.record_native_refusal(
                        site,
                        "content_latch_persist_capacity_unknown",
                        Some(NativeUnavailable::Capacity),
                    );
                    self.state.native.content_latch = NativeContentLatchState::Unknown;
                    self.state.native.content_latch_prior_codex_digests.clear();
                    self.state.native.unavailable_clearable = false;
                    self.state.native.persisted_content_latch_dirty = true;
                }
                Ok(Ok(Err(reason))) => {
                    self.record_native_refusal(site, "content_latch_persist_failed", Some(reason));
                    return Err(reason);
                }
                Ok(Err(_)) | Err(_) => {
                    self.record_native_refusal(
                        site,
                        "content_latch_persist_failed",
                        Some(NativeUnavailable::Indeterminate),
                    );
                    return Err(NativeUnavailable::Indeterminate);
                }
            }
        }
        Err(NativeUnavailable::Indeterminate)
    }

    /// Best-effort flush of any dirty content-latch state durably to disk and await ack.
    pub(super) async fn persist_native_content_latch_if_needed(&mut self, site: &'static str) {
        let _ = self.try_persist_native_content_latch_if_needed(site).await;
    }

    /// Durably remove the persisted content-latch file before clearing the in-memory latch.
    /// Fails closed if the removal fails or times out so memory never clears while disk stays
    /// latched.
    pub(super) async fn clear_persisted_native_content_latch(
        &mut self,
        site: &'static str,
    ) -> Result<(), xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable>
    {
        use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
        let limit = self.native_timeouts().capture_write;
        let started = tokio::time::Instant::now();
        let reply = self.persistence.persist_native_content_latch_and_ack(None);
        let result = tokio::time::timeout(limit, reply).await;
        if result.is_err() {
            self.record_native_timeout(site, limit, started);
        }
        match result {
            Ok(Ok(Ok(()))) => {
                self.state.native.persisted_content_latch_dirty = false;
                self.state.native.persisted_content_latch_present = false;
                Ok(())
            }
            Ok(Ok(Err(reason))) => {
                self.record_native_refusal(site, "content_latch_clear_failed", Some(reason));
                Err(reason)
            }
            Ok(Err(_)) | Err(_) => {
                self.record_native_refusal(
                    site,
                    "content_latch_clear_failed",
                    Some(NativeUnavailable::Indeterminate),
                );
                Err(NativeUnavailable::Indeterminate)
            }
        }
    }

    /// Load and validate any durably persisted content latch at boot (`bootstrap_native_history`)
    /// or in-process reload (`reload_native_history_from_disk`, `reload_after_reject_timeout`).
    /// Absence (`Ok(None)`) means no persisted content latch (older or clean session). Any corrupt,
    /// mismatched, unsupported, unreadable, or timed-out latch record fails closed as `Unknown`.
    pub(super) async fn load_persisted_native_content_latch(
        &mut self,
        site: &'static str,
    ) -> Result<(), xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable>
    {
        use crate::persistence::native::{
            NATIVE_CONTENT_LATCH_SCHEMA_VERSION, NativeContentLatchState,
        };
        use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
        let limit = if site == "bootstrap_read" {
            self.native_timeouts().bootstrap_read
        } else {
            self.native_timeouts().reload_read
        };
        let started = tokio::time::Instant::now();
        let reply = self.persistence.read_native_content_latch();
        let result = tokio::time::timeout(limit, reply).await;
        if result.is_err() {
            self.record_native_timeout(site, limit, started);
        }
        match result {
            Ok(Ok(Ok(None))) => Ok(()),
            Ok(Ok(Ok(Some(persisted)))) => {
                self.state.native.persisted_content_latch_present = true;
                if persisted.schema_version != NATIVE_CONTENT_LATCH_SCHEMA_VERSION {
                    self.record_native_refusal(
                        site,
                        "content_latch_unsupported_version",
                        Some(NativeUnavailable::UnsupportedVersion),
                    );
                    self.fail_native_known_bad_with_options(
                        NativeUnavailable::UnsupportedVersion,
                        false,
                        None,
                        true,
                        None,
                        false,
                    );
                    return Err(NativeUnavailable::UnsupportedVersion);
                }
                let lineage_invalid = matches!(persisted.lineage.as_deref(), Some(""))
                    || matches!(
                        (
                            persisted.lineage.as_deref(),
                            self.state.native.lineage.as_deref(),
                        ),
                        (Some(persisted_lineage), Some(expected_lineage))
                            if !expected_lineage.is_empty() && persisted_lineage != expected_lineage
                    );
                if lineage_invalid {
                    let reason = if Self::manual_compact_recovery_class(persisted.reason)
                        == super::ManualCompactRecoveryClass::Content
                    {
                        persisted.reason
                    } else {
                        NativeUnavailable::StaleHistory
                    };
                    self.record_native_refusal(site, "content_latch_lineage_mismatch", Some(reason));
                    self.fail_native_known_bad_with_options(reason, false, None, true, None, false);
                    return Err(reason);
                }
                let known_bad_active = self.state.native.unavailable.is_some()
                    && !self.state.native.unavailable_clearable;
                let clearable_allowed =
                    Self::is_clearable_io_reason(persisted.reason) && !known_bad_active;
                // When restoring a clearable Indeterminate at boot or explicit disk reload, arm
                // `reload_after_reject` so automatic recovery runs and clears once disk is verified.
                // During `reload_read`, `reload_after_reject` was just cleared for the reload itself.
                let clearable_needs_reload = site != "reload_read";
                match persisted.state {
                    NativeContentLatchState::None => {
                        self.record_native_refusal(
                            site,
                            "content_latch_invalid_state",
                            Some(NativeUnavailable::InvalidReference),
                        );
                        self.fail_native_known_bad_with_options(
                            NativeUnavailable::InvalidReference,
                            false,
                            None,
                            true,
                            None,
                            false,
                        );
                        Err(NativeUnavailable::InvalidReference)
                    }
                    NativeContentLatchState::Unknown => {
                        self.fail_native_known_bad_with_options(
                            persisted.reason,
                            false,
                            None,
                            true,
                            None,
                            false,
                        );
                        Ok(())
                    }
                    NativeContentLatchState::ClearableUnknown => {
                        if clearable_allowed {
                            self.fail_native_clearable_with_cause_and_prior(
                                persisted.reason,
                                clearable_needs_reload,
                                None,
                                true,
                                None,
                                false,
                            );
                        } else {
                            self.fail_native_known_bad_with_options(
                                persisted.reason,
                                false,
                                None,
                                true,
                                None,
                                false,
                            );
                        }
                        Ok(())
                    }
                    NativeContentLatchState::Causes(causes) => {
                        let valid = !causes.is_empty()
                            && causes
                                .iter()
                                .all(|c| !c.request.is_empty() && !c.item_digests.is_empty());
                        if !valid {
                            self.record_native_refusal(
                                site,
                                "content_latch_invalid_causes",
                                Some(persisted.reason),
                            );
                            self.fail_native_known_bad_with_options(
                                persisted.reason,
                                false,
                                None,
                                true,
                                None,
                                false,
                            );
                            return Ok(());
                        }
                        let mut prior_map: std::collections::BTreeMap<
                            (String, u64, u64),
                            std::collections::BTreeSet<String>,
                        > = std::collections::BTreeMap::new();
                        for entry in persisted.prior_codex_digests {
                            let digests = entry.digests;
                            prior_map
                                .entry((entry.request, entry.lease, entry.turn))
                                .and_modify(|existing| existing.retain(|d| digests.contains(d)))
                                .or_insert(digests);
                        }
                        for cause in causes {
                            let key = (cause.request.clone(), cause.lease, cause.turn);
                            let prior = prior_map.get(&key).cloned();
                            self.fail_native_known_bad_with_options(
                                persisted.reason,
                                false,
                                Some(cause),
                                true,
                                prior,
                                false,
                            );
                        }
                        Ok(())
                    }
                    NativeContentLatchState::ClearableCauses(causes) => {
                        let valid = !causes.is_empty()
                            && causes
                                .iter()
                                .all(|c| !c.request.is_empty() && !c.item_digests.is_empty());
                        if !valid {
                            self.record_native_refusal(
                                site,
                                "content_latch_invalid_causes",
                                Some(persisted.reason),
                            );
                            self.fail_native_known_bad_with_options(
                                persisted.reason,
                                false,
                                None,
                                true,
                                None,
                                false,
                            );
                            return Ok(());
                        }
                        let mut prior_map: std::collections::BTreeMap<
                            (String, u64, u64),
                            std::collections::BTreeSet<String>,
                        > = std::collections::BTreeMap::new();
                        for entry in persisted.prior_codex_digests {
                            let digests = entry.digests;
                            prior_map
                                .entry((entry.request, entry.lease, entry.turn))
                                .and_modify(|existing| existing.retain(|d| digests.contains(d)))
                                .or_insert(digests);
                        }
                        for cause in causes {
                            let key = (cause.request.clone(), cause.lease, cause.turn);
                            let prior = prior_map.get(&key).cloned();
                            if clearable_allowed {
                                self.fail_native_clearable_with_cause_and_prior(
                                    persisted.reason,
                                    clearable_needs_reload,
                                    Some(cause),
                                    true,
                                    prior,
                                    false,
                                );
                            } else {
                                self.fail_native_known_bad_with_options(
                                    persisted.reason,
                                    false,
                                    Some(cause),
                                    true,
                                    prior,
                                    false,
                                );
                            }
                        }
                        Ok(())
                    }
                }
            }
            Ok(Ok(Err(reason))) if Self::is_clearable_io_reason(reason) => {
                self.record_native_refusal(site, "content_latch_read_failed", Some(reason));
                self.fail_native_io(reason, true);
                Err(reason)
            }
            Ok(Ok(Err(reason))) => {
                self.state.native.persisted_content_latch_present = true;
                self.record_native_refusal(site, "content_latch_read_failed", Some(reason));
                self.fail_native_known_bad_with_options(reason, false, None, true, None, false);
                Err(reason)
            }
            Ok(Err(_)) => {
                self.record_native_refusal(
                    site,
                    "content_latch_reply_dropped",
                    Some(NativeUnavailable::Indeterminate),
                );
                self.fail_native_io(NativeUnavailable::Indeterminate, true);
                Err(NativeUnavailable::Indeterminate)
            }
            Err(_) => {
                self.record_native_refusal(
                    site,
                    "content_latch_read_timeout",
                    Some(NativeUnavailable::Indeterminate),
                );
                self.fail_native_io(NativeUnavailable::Indeterminate, true);
                Err(NativeUnavailable::Indeterminate)
            }
        }
    }

    /// Latch a storage-I/O / unknown-outcome failure (`Indeterminate` is clearable; non-clearable
    /// reasons such as pre-publish `Persistence` delegate to `fail_native_known_bad`).
    /// Never overwrites or downgrades an earlier known-bad latch.
    pub(super) fn fail_native_io(
        &mut self,
        reason: xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
        needs_reload: bool,
    ) {
        self.fail_native_io_with_cause(reason, needs_reload, None);
    }

    pub(super) fn fail_native_io_with_cause(
        &mut self,
        reason: xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
        needs_reload: bool,
        cause: Option<crate::persistence::native::NativeContentLatchCause>,
    ) {
        self.fail_native_io_with_cause_and_prior(reason, needs_reload, cause, None);
    }

    pub(super) fn fail_native_io_with_cause_and_prior(
        &mut self,
        reason: xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
        needs_reload: bool,
        cause: Option<crate::persistence::native::NativeContentLatchCause>,
        prior_codex_digests: Option<std::collections::BTreeSet<String>>,
    ) {
        if !Self::is_clearable_io_reason(reason) {
            self.fail_native_known_bad_with_options(
                reason,
                needs_reload,
                cause,
                false,
                prior_codex_digests,
                true,
            );
            return;
        }
        if self.state.native.unavailable.is_none() {
            self.state.native.unavailable = Some(reason);
            self.state.native.unavailable_clearable = true;
        }
        self.state.native.unavailable_epoch =
            self.state.native.unavailable_epoch.saturating_add(1);
        self.state.native.reload_after_reject |= needs_reload;
    }

    fn record_lease_capture_failure(
        slot: &mut Option<
            xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
        >,
        reason: xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
    ) {
        if slot.is_none()
            || (!Self::is_clearable_io_reason(reason)
                && slot.is_some_and(Self::is_clearable_io_reason))
        {
            *slot = Some(reason);
        }
    }

    pub(super) fn read_native_history_result(
        &self,
    ) -> Result<
        crate::persistence::native::NativeRead,
        xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
    > {
        use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
        if let Some(reason) = self.state.native.unavailable {
            Err(reason)
        } else if self.state.native.reload_after_reject {
            // q2: transient; memory may lag the disk. Does not set `unavailable`.
            Err(NativeUnavailable::Indeterminate)
        } else if let Some(checkpoint) = &self.state.native.checkpoint
            && let Err(reason) = checkpoint.matches_history(&self.state.conversation)
        {
            Err(reason)
        } else if let Some(lineage) = &self.state.native.lineage {
            Ok(crate::persistence::native::NativeRead {
                lineage: lineage.clone(),
                checkpoint: self.state.native.checkpoint.clone(),
            })
        } else {
            Err(NativeUnavailable::Persistence)
        }
    }

    /// Raise `install_generation` and `binding_generation` above any producing/compound
    /// generation present in the installed checkpoint. Returns `true` when floors were raised
    /// without overflow, or `false` if `Capacity` overflowed and latched.
    pub(super) fn raise_native_generation_floors(&mut self) -> bool {
        let producing = self
            .state
            .native
            .checkpoint
            .as_ref()
            .map_or(0, |checkpoint| {
                checkpoint
                    .source
                    .producing_bindings
                    .iter()
                    .filter_map(|binding| binding.generation)
                    .max()
                    .unwrap_or(0)
            });
        let compound = self
            .state
            .native
            .checkpoint
            .as_ref()
            .and_then(|checkpoint| checkpoint.compound_proof.as_ref())
            .map_or(0, |proof| proof.metadata().binding_generation);
        match producing.max(compound).checked_add(1) {
            Some(floor) => {
                self.state.native.install_generation =
                    self.state.native.install_generation.max(floor);
                self.state.native.binding_generation =
                    self.state.native.binding_generation.max(floor);
                true
            }
            None => {
                self.record_native_refusal(
                    "generation_floor",
                    "capacity_overflow",
                    Some(xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::Capacity),
                );
                self.fail_native_known_bad(
                    xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::Capacity,
                    false,
                );
                false
            }
        }
    }

    fn note_native_history_change(&mut self) {
        if let Some(revision) = self.state.native.history_revision.checked_add(1) {
            self.state.native.history_revision = revision;
        } else {
            self.record_native_refusal(
                "history_revision",
                "capacity_overflow",
                Some(xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::Capacity),
            );
            self.fail_native_known_bad(
                xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::Capacity,
                false,
            );
        }
    }
    /// Apply `mutate` and drive the derived-state matrix for `kind`.
    /// Persists only when `mutate` reports a nonzero change count.
    /// Returns that count plus, for the strip flavor, the disk acknowledgement.
    pub(super) fn rewrite_history(
        &mut self,
        kind: HistoryRewrite,
        mutate: impl FnOnce(&mut Vec<ConversationItem>) -> usize,
    ) -> (usize, Option<StripAck>) {
        let snapshots_capture = matches!(
            kind,
            HistoryRewrite::IntegrityRepair
                | HistoryRewrite::ModelBoundStrip
                | HistoryRewrite::SwitchProjection
        );
        if matches!(
            kind,
            HistoryRewrite::IntegrityRepair | HistoryRewrite::RetainedPrune
        ) && self.rewrites_settle()
        {
            return (self.queue_native_rewrite(kind, mutate), None);
        }
        // kp-wedge item 6 (formal's strip addendum, lab 76b4b59, spec/StripRoute.tla): with a
        // settling storage the strip-flavor writers are rewrite intents too. Memory is not
        // touched here; the caller settles the intent and memory takes the image, and the pin
        // clears, only on the ack (`install_rewritten_conversation`). The write is the first
        // compound over an anchored head, else the guarded plain write (`before`, stalehead).
        if matches!(
            kind,
            HistoryRewrite::ImageStrip
                | HistoryRewrite::ModelBoundStrip
                | HistoryRewrite::SwitchProjection
        ) && self.rewrites_settle()
        {
            let changed = self.queue_strip_rewrite(kind, mutate);
            return (changed, (changed > 0).then_some(StripAck::Settle));
        }
        // Formal G3-L1a: when an in-place strip/switch runs on non-settling storage while a
        // reload is pending (an unread sidecar may sit on disk) or a content latch exists, do NOT
        // mutate memory or fire-and-forget the sidecar write here. Refuse if reload is pending, or
        // return `PendingLatchPersist` so `reply_strip` awaits the timeout-bounded `Unknown`
        // sidecar persist first and refuses the rewrite (leaving memory and disk unchanged) if
        // persisting the sidecar fails. Sessions with no latch and no pending reload pay nothing.
        if matches!(
            kind,
            HistoryRewrite::ImageStrip
                | HistoryRewrite::ModelBoundStrip
                | HistoryRewrite::SwitchProjection
        ) && (self.state.native.reload_after_reject || self.has_active_content_latch())
        {
            let mut candidate = self.state.conversation.clone();
            let changed = mutate(&mut candidate);
            if changed == 0 {
                return (0, None);
            }
            if self.state.native.reload_after_reject {
                return (changed, Some(StripAck::RefusedReloadPending));
            }
            return (
                changed,
                Some(StripAck::PendingLatchPersist {
                    candidate,
                    snapshots_capture,
                }),
            );
        }
        if snapshots_capture {
            self.snapshot_turn_slice();
        }
        let ends_before = self.unsettled_end_snapshot();
        let changed = mutate(&mut self.state.conversation);
        if changed > 0 {
            self.retarget_unsettled_primary_ends(ends_before);
        }
        let mut disk_ack = None;
        if changed > 0 {
            self.state.native.loaded_pin = None; // kp-wedge item 1: a whole-file write
            self.state.native.load_disk_baseline = None;
            self.note_native_history_change();
            match kind {
                HistoryRewrite::IntegrityRepair | HistoryRewrite::RetainedPrune => {
                    self.persistence.replace_history(&self.state.conversation);
                }
                HistoryRewrite::ImageStrip
                | HistoryRewrite::ModelBoundStrip
                | HistoryRewrite::SwitchProjection => {
                    disk_ack = Some(StripAck::Disk(
                        self.persistence
                            .replace_history_for_strip_and_ack(&self.state.conversation),
                    ));
                }
            }
        }
        if snapshots_capture {
            self.rebase_turn_capture_offset();
        }
        (changed, disk_ack)
    }
    /// Prefix rewrites are native compounds once memory knows a compound checkpoint, an anchored
    /// non-compound one, or holds a pending projection (n15, RECON=split). Otherwise the ordinary
    /// replace runs as before.
    pub(super) fn rewrites_settle(&self) -> bool {
        self.native_rewrites_are_compound() || self.persistence.acked_history_rewrites()
    }

    /// kp-wedge (formal's B_anchor step 4): a non-compound checkpoint with a legacy head anchor
    /// routes its rewrites as compounds too, so they commit as the first compound instead of a
    /// plain replace that leaves the checkpoint describing the old history (the wedge). Only a
    /// checkpoint that still describes memory's history can be extended: the settle reads the
    /// disk authority with `matches_history`, so over an already stale checkpoint (an earlier
    /// plain replace changed the history) the compound could never commit and compaction would
    /// fail with `compaction_not_committed`. That case keeps the plain path.
    pub(super) fn native_rewrites_are_compound(&self) -> bool {
        self.state.native.pending_projection.is_some()
            || self
                .state
                .native
                .checkpoint
                .as_ref()
                .is_some_and(|checkpoint| {
                    checkpoint.compound_lineage
                        || (checkpoint.rewrite_anchor().is_some()
                            && checkpoint.matches_history(&self.state.conversation).is_ok())
                })
    }

    /// kp-wedge (B_anchor step 1): a checkpoint an ordinary (non-compound) commit publishes
    /// carries that commit's legacy head digest, the anchor of its first compound.
    fn anchor_on_legacy_head(
        candidate: std::sync::Arc<crate::persistence::native::NativeCheckpoint>,
        transaction: &str,
    ) -> std::sync::Arc<crate::persistence::native::NativeCheckpoint> {
        if candidate.compound_lineage {
            return candidate;
        }
        match candidate.legacy_head_digest(transaction) {
            Ok(anchor) => {
                let mut anchored = (*candidate).clone();
                anchored.legacy_anchor = Some(anchor);
                std::sync::Arc::new(anchored)
            }
            Err(_) => candidate,
        }
    }

    /// kp-compact-race, kp-compact-window: carry the window into `image`. The compaction's image
    /// is built from a read at `snapshot_len`, and its replace takes the whole conversation as its
    /// base, so every item memory took after the first `snapshot_len` items would otherwise be
    /// dropped: a result leaves its call unanswered, and a new assistant tool call with its result
    /// is lost, so the turn's later results come back as orphans.
    ///
    /// The window is taken in conversation order. A tool result is kept only when its call is
    /// present, either in the image or carried earlier in the window, and the call has no result
    /// there yet; a result whose call the image holds goes right after that call's group (see
    /// [`Self::end_of_call_group`]), and one whose call came from the window follows it the same
    /// way. A result for a call the compaction summarised has nothing to answer and is left out.
    /// Every other item goes at the end of the image, in order: it happened after everything the
    /// image holds.
    ///
    /// `false` when memory no longer starts with the items the snapshot digested: shorter, or
    /// rewritten under the compaction. An integrity repair (a synthetic result inserted, a
    /// duplicate result removed) in that prefix shifts every later index, so `memory[len..]` would
    /// carry an item the summary covers or drop one it does not.
    pub(super) fn carry_window_after_snapshot(
        &self,
        image: &mut Vec<ConversationItem>,
        snapshot: &crate::CompactionSnapshot,
    ) -> bool {
        if !snapshot.is_prefix_of(&self.state.conversation) {
            return false;
        }
        let window = &self.state.conversation[snapshot.len..];
        for item in window {
            match item {
                ConversationItem::ToolResult(result) => {
                    let id = result.tool_call_id.as_str();
                    let call_in_image = image.iter().any(|kept| {
                        matches!(kept, ConversationItem::Assistant(assistant)
                            if assistant.tool_calls.iter().any(|call| call.id.as_ref() == id))
                    });
                    if call_in_image && !xai_grok_sampling_types::tool_call_has_result(image, id) {
                        let at = Self::end_of_call_group(image, id);
                        image.insert(at, item.clone());
                    }
                }
                ConversationItem::Discovery { item: discovery } if discovery.is_client_output() => {
                    use xai_grok_sampling_types::conversation::tool_search::ToolSearchKind;
                    let call_kind = match discovery.kind() {
                        ToolSearchKind::Output => ToolSearchKind::Call,
                        ToolSearchKind::InteractionsOutput => ToolSearchKind::InteractionsCall,
                        _ => {
                            image.push(item.clone());
                            continue;
                        }
                    };
                    if let Some(call_id) = discovery.call_id() {
                        let call_in_image = image.iter().any(|kept| {
                            matches!(
                                kept,
                                ConversationItem::Discovery { item }
                                    if item.kind() == call_kind && item.call_id() == Some(call_id)
                            )
                        });
                        let output_in_image = image.iter().any(|kept| {
                            matches!(
                                kept,
                                ConversationItem::Discovery { item }
                                    if item.kind() == discovery.kind()
                                        && item.call_id() == Some(call_id)
                            )
                        });
                        if call_in_image && !output_in_image {
                            image.push(item.clone());
                        }
                    } else {
                        image.push(item.clone());
                    }
                }
                _ => {
                    image.push(item.clone());
                }
            }
        }
        true
    }

    /// The index just after the group that holds `call_id`: the Assistant item with the call,
    /// plus the tool results that follow it and answer one of its calls. A carried result goes
    /// there, so it sits with its call instead of after a summary or reminder that follows the
    /// group in the compacted image. `image.len()` when the image has no such Assistant item.
    fn end_of_call_group(image: &[ConversationItem], call_id: &str) -> usize {
        let is_call_owner = |item: &ConversationItem| {
            matches!(item, ConversationItem::Assistant(assistant)
                if assistant.tool_calls.iter().any(|call| call.id.as_ref() == call_id))
        };
        let Some(owner) = image.iter().position(is_call_owner) else {
            return image.len();
        };
        let ConversationItem::Assistant(assistant) = &image[owner] else {
            return image.len();
        };
        let sibling_ids: Vec<&str> = assistant.tool_calls.iter().map(|call| call.id.as_ref()).collect();
        let mut end = owner + 1;
        while let Some(ConversationItem::ToolResult(result)) = image.get(end) {
            if !sibling_ids.contains(&result.tool_call_id.as_str()) {
                break;
            }
            end += 1;
        }
        end
    }

    /// A full replace outside compaction (formal's N1: the system-head swap, goal pruning, model
    /// switch, rewind, session mode and repair_history) takes the same guarded settle as a
    /// compaction: a compound (the first one, anchored, on a non-compound checkpoint) or the
    /// guarded plain replace, and memory installs it only on the ack. Without a settling storage
    /// it is the ordinary replace.
    pub(super) fn replace_conversation_guarded(&mut self, items: Vec<ConversationItem>) {
        debug_assert!(
            self.state.answer_window.is_empty() && self.state.deferred_pushes.is_empty(),
            "whole-history replace_conversation_guarded must run through replace_history_releasing_answer_window"
        );
        self.replace_conversation_guarded_inner(items);
    }

    fn replace_conversation_guarded_inner(&mut self, items: Vec<ConversationItem>) {
        if self.rewrites_settle()
            && let Ok(base_boundary) =
                crate::persistence::native::history_boundary(&self.state.conversation)
        {
            self.state.native.pending_rewrite =
                Some(crate::persistence::native::NativeRewriteIntent {
                    kind: "replace",
                    base_len: self.state.conversation.len(),
                    base_boundary,
                    image: items,
                    compaction: false,
                    reseed: true,
                    strip_backup: false,
                });
            return;
        }
        self.replace_conversation_inner(items, false);
    }

    /// Compute a retained prune, stranded-reminder pop or integrity repair without touching
    /// memory. A tail-only repair (a synthetic result after a trailing call) is appended at once;
    /// any other change waits as the rewrite intent for its compound, and a second rewrite while
    /// one waits is deferred to its next trigger. Returns the change count applied to memory.
    fn queue_native_rewrite(
        &mut self,
        kind: HistoryRewrite,
        mutate: impl FnOnce(&mut Vec<ConversationItem>) -> usize,
    ) -> usize {
        if self.state.native.pending_rewrite.is_some() {
            tracing::debug!(?kind, "native rewrite deferred: another rewrite is waiting");
            return 0;
        }
        let mut image = self.state.conversation.clone();
        if mutate(&mut image) == 0 {
            return 0;
        }
        let base_len = self.state.conversation.len();
        let Ok(base_boundary) =
            crate::persistence::native::history_boundary(&self.state.conversation)
        else {
            return 0;
        };
        let tail_only = matches!(kind, HistoryRewrite::IntegrityRepair)
            && image.len() > base_len
            && crate::persistence::native::history_boundary(&image[..base_len])
                .is_ok_and(|boundary| boundary == base_boundary);
        if tail_only {
            // The repaired tail is appended; the chat file is never replaced for it.
            self.snapshot_turn_slice();
            for item in &image[base_len..] {
                self.persistence.persist_message(item);
                if let Some((disk_items, _)) = self.state.native.load_disk_baseline.as_mut() {
                    disk_items.push(item.clone());
                }
            }
            let appended = image.len() - base_len;
            self.state.conversation = image;
            self.note_native_history_change();
            self.rebase_turn_capture_offset();
            return appended;
        }
        self.state.native.pending_rewrite =
            Some(crate::persistence::native::NativeRewriteIntent {
                kind: match kind {
                    HistoryRewrite::RetainedPrune => "retained_prune",
                    _ => "integrity_repair",
                },
                base_len,
                base_boundary,
                image,
                compaction: false,
                reseed: false,
                strip_backup: false,
            });
        0
    }

    /// kp-wedge item 6: queue a strip-flavor rewrite (or, with `mutate` a no-op that reports
    /// zero, `RewriteHistoryAcked`'s rewrite of memory's own history) as the waiting intent
    /// without touching memory. Returns the change count the intent carries.
    /// `handle_command`'s prelude has settled any earlier intent (the settle takes it whatever the
    /// outcome), so none is waiting here and a strip never finds the slot taken.
    pub(super) fn queue_strip_rewrite(
        &mut self,
        kind: HistoryRewrite,
        mutate: impl FnOnce(&mut Vec<ConversationItem>) -> usize,
    ) -> usize {
        debug_assert!(self.state.native.pending_rewrite.is_none());
        let mut image = self.state.conversation.clone();
        let changed = mutate(&mut image);
        if changed == 0 {
            return 0;
        }
        let Ok(base_boundary) =
            crate::persistence::native::history_boundary(&self.state.conversation)
        else {
            return 0;
        };
        self.state.native.pending_rewrite =
            Some(crate::persistence::native::NativeRewriteIntent {
                kind: match kind {
                    HistoryRewrite::ImageStrip => "image_strip",
                    HistoryRewrite::ModelBoundStrip => "model_bound_strip",
                    _ => "switch_projection",
                },
                base_len: self.state.conversation.len(),
                base_boundary,
                image,
                compaction: false,
                reseed: false,
                strip_backup: true,
            });
        changed
    }

    /// kp-wedge item 6: answer a strip-flavor command. A settled intent replies after the settle
    /// (in-actor): `Applied` when memory took the image on the ack, else `WriteFailed` with memory
    /// unchanged. The no-settle path keeps its off-actor disk ack.
    ///
    /// The in-actor wait needs no parking (formal SettleWait, lab f19e570): every wait on the
    /// settle path has its own 5 s deadline (`NativeTimeouts`), so a strip reply waits at most 4 of
    /// them (20 s: the cancel-ack settle, the authority read, the persist, the landed read) and a
    /// compaction-acked reply at most 7 (35 s: the reconcile reads and one retry read add 3).
    /// Commands and reads queued behind it wait for it; each command is bounded, the queue is
    /// not.
    pub(super) async fn reply_strip(
        &mut self,
        strip: Option<(usize, StripAck)>,
        reply: tokio::sync::oneshot::Sender<crate::StripOutcome>,
    ) {
        match strip {
            None => {
                let _ = reply.send(crate::StripOutcome::NoMatch);
            }
            Some((stripped, StripAck::Settle)) => {
                let outcome = if self.settle_native_rewrite().await {
                    crate::StripOutcome::Applied { stripped }
                } else {
                    crate::StripOutcome::WriteFailed { stripped }
                };
                let _ = reply.send(outcome);
            }
            Some((stripped, StripAck::RefusedReloadPending)) => {
                self.record_native_refusal(
                    "rewrite_invalidate",
                    "reload_pending",
                    Some(xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::Indeterminate),
                );
                let _ = reply.send(crate::StripOutcome::WriteFailed { stripped });
            }
            Some((
                stripped,
                StripAck::PendingLatchPersist {
                    candidate,
                    snapshots_capture,
                },
            )) => {
                // Formal G3-L1a: await the timeout-bounded `Unknown` sidecar promotion before
                // applying the in-place rewrite. If sidecar persistence fails, refuse the rewrite
                // and leave both memory and disk conversation unchanged (rolling back in-memory
                // latch promotion).
                if self
                    .try_invalidate_content_latch_for_inplace_mutation("rewrite_invalidate")
                    .await
                    .is_err()
                {
                    let _ = reply.send(crate::StripOutcome::WriteFailed { stripped });
                    return;
                }
                if snapshots_capture {
                    self.snapshot_turn_slice();
                }
                let ends_before = self.unsettled_end_snapshot();
                self.state.conversation = candidate;
                self.retarget_unsettled_primary_ends(ends_before);
                self.state.native.loaded_pin = None; // kp-wedge item 1: a whole-file write
                self.state.native.load_disk_baseline = None;
                self.note_native_history_change();
                let ack_rx = self
                    .persistence
                    .replace_history_for_strip_and_ack(&self.state.conversation);
                if snapshots_capture {
                    self.rebase_turn_capture_offset();
                }
                tokio::spawn(async move {
                    let outcome = match ack_rx.await {
                        Ok(Ok(())) => crate::StripOutcome::Applied { stripped },
                        Ok(Err(_)) | Err(_) => crate::StripOutcome::WriteFailed { stripped },
                    };
                    let _ = reply.send(outcome);
                });
            }
            Some((stripped, StripAck::Disk(ack_rx))) => {
                // Await the disk ack off-actor: the persistence channel already orders the write,
                // and blocking here would stall reads behind an fsync.
                tokio::spawn(async move {
                    let outcome = match ack_rx.await {
                        Ok(Ok(())) => crate::StripOutcome::Applied { stripped },
                        Ok(Err(_)) | Err(_) => crate::StripOutcome::WriteFailed { stripped },
                    };
                    let _ = reply.send(outcome);
                });
            }
        }
    }

    /// kp-wedge item 6: `RewriteHistoryAcked` with a settling storage. The rewrite of memory's
    /// own history is an intent through the settle like the strips (no strip bypass, no pin
    /// clear before the ack). Returns whether it landed.
    pub(super) async fn settle_history_rewrite_acked(&mut self) -> bool {
        // handle_command's prelude settled any earlier intent.
        debug_assert!(self.state.native.pending_rewrite.is_none());
        let Ok(base_boundary) =
            crate::persistence::native::history_boundary(&self.state.conversation)
        else {
            return false;
        };
        self.state.native.pending_rewrite =
            Some(crate::persistence::native::NativeRewriteIntent {
                kind: "rewrite_history_acked",
                base_len: self.state.conversation.len(),
                base_boundary,
                image: self.state.conversation.clone(),
                compaction: false,
                reseed: false,
                strip_backup: true,
            });
        self.settle_native_rewrite().await
    }

    /// Commit the waiting rewrite as one native compound (n15, RECON=split): CAS on the
    /// authority memory knows, then the rewritten checkpoint and history behind the authority
    /// Commit the pending rewrite through its compound (native) or plain guarded path before
    /// memory takes the image. Memory takes the image (plus anything appended since) only when the
    /// write is acknowledged. A stale authority (a landed projection is pending, or disk moved) or
    /// a failed write changes nothing; the rewrite runs again at its next trigger. Returns whether
    /// memory took the rewrite.
    pub(super) async fn settle_native_rewrite(&mut self) -> bool {
        match self.settle_native_rewrite_detailed().await {
            Ok(()) => true,
            Err(refusal) => {
                self.record_native_refusal(
                    "rewrite_settle",
                    refusal.branch.as_str(),
                    refusal.unavailable,
                );
                false
            }
        }
    }

    /// The chat file items and `before` fingerprint memory expects on disk, accounting for
    /// `load_disk_baseline` (when `ChatState::new` repaired a dangling tool call in memory without
    /// rewriting disk) and `loaded_pin` (kp-wedge item 1, c_raw).
    pub(super) fn current_disk_before(
        &self,
    ) -> Result<
        (
            Vec<ConversationItem>,
            xai_grok_sampling_types::conversation::native_search_history::NativeHistoryBefore,
        ),
        xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
    > {
        if let Some((disk_items, disk_pin)) = self.state.native.load_disk_baseline.as_ref() {
            let before_file = disk_pin
                .as_ref()
                .and_then(|pin| pin.before(disk_items))
                .map_or_else(
                    || crate::persistence::native::canonical_before(disk_items),
                    Ok,
                )?;
            Ok((disk_items.clone(), before_file))
        } else {
            let before_file = self
                .state
                .native
                .loaded_pin
                .as_ref()
                .and_then(|pin| pin.before(&self.state.conversation))
                .map_or_else(
                    || crate::persistence::native::canonical_before(&self.state.conversation),
                    Ok,
                )?;
            Ok((self.state.conversation.clone(), before_file))
        }
    }

    pub(super) async fn settle_native_rewrite_detailed(
        &mut self,
    ) -> Result<(), crate::NativeRewriteRefusal> {
        use crate::persistence::native::{
            NativeHistoryRewrite, NativeTimedOutRewrite, history_boundary,
        };
        use crate::{NativeRewriteRefusal, NativeRewriteRefusalBranch};
        use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
        let make_refusal =
            |actor: &Self,
             branch: NativeRewriteRefusalBranch,
             disk_generation: Option<u64>,
             compound_route: bool,
             cause: Option<NativeUnavailable>| {
                NativeRewriteRefusal {
                    branch,
                    unavailable: actor.state.native.unavailable.or(cause),
                    last_timeout_site: actor.state.native.last_timeout_site,
                    memory_generation: actor
                        .state
                        .native
                        .checkpoint
                        .as_ref()
                        .map(|checkpoint| checkpoint.record.generation),
                    disk_generation,
                    compound_route,
                }
            };
        let Some(mut intent) = self.state.native.pending_rewrite.take() else {
            return Err(make_refusal(
                self,
                NativeRewriteRefusalBranch::NoIntent,
                None,
                false,
                None,
            ));
        };
        if self.state.native.reload_after_reject {
            let compound_route = self.native_rewrites_are_compound();
            tracing::info!(
                kind = intent.kind,
                "native rewrite deferred: reload after timeout is still pending"
            );
            return Err(make_refusal(
                self,
                NativeRewriteRefusalBranch::ReloadPending,
                None,
                compound_route,
                None,
            ));
        }
        let mut reconciled = false;
        loop {
            let conversation = &self.state.conversation;
            if conversation.len() < intent.base_len
                || history_boundary(&conversation[..intent.base_len]).ok()
                    != Some(intent.base_boundary.clone())
            {
                tracing::info!(kind = intent.kind, "native rewrite dropped: memory changed under it");
                return Err(make_refusal(
                    self,
                    NativeRewriteRefusalBranch::MemoryChanged,
                    None,
                    self.native_rewrites_are_compound(),
                    None,
                ));
            }
            let before = conversation.clone();
            let mut after = intent.image.clone();
            after.extend_from_slice(&before[intent.base_len..]);
            // kp-wedge item 1 (c_raw): the chat file memory expects is the raw bytes its load read
            // (plus the lines appended since) while memory still starts with that load. When
            // `ChatState::new` repaired a dangling tool call in memory without rewriting disk,
            // `load_disk_baseline` carries disk's actual items and raw pin so `before` matches
            // `chat_history.jsonl` byte-for-byte.
            let Ok((disk_before, before_file)) = self.current_disk_before() else {
                return Err(make_refusal(
                    self,
                    NativeRewriteRefusalBranch::BeforeEncodeFailed,
                    None,
                    self.native_rewrites_are_compound(),
                    None,
                ));
            };
            // The plain path (no pending projection, no compound lineage) is the guarded replace:
            // the storage refuses it under a compound authority and checks `before`.
            let compound_route = self.native_rewrites_are_compound();
            let write = if compound_route {
                let read_limit = std::time::Duration::from_secs(5);
                let read_started = tokio::time::Instant::now();
                let read = match tokio::time::timeout(
                    read_limit,
                    self.persistence.read_native_history(),
                )
                .await
                {
                    Ok(Ok(Ok(read))) => read,
                    Err(_) => {
                        self.record_native_timeout("rewrite_read", read_limit, read_started);
                        tracing::info!(
                            kind = intent.kind,
                            "native rewrite deferred: the disk authority could not be read"
                        );
                        return Err(make_refusal(
                            self,
                            NativeRewriteRefusalBranch::DiskReadFailed,
                            None,
                            true,
                            Some(NativeUnavailable::Indeterminate),
                        ));
                    }
                    other => {
                        let cause = match &other {
                            Ok(Ok(Err(reason))) => Some(*reason),
                            _ => Some(NativeUnavailable::Indeterminate),
                        };
                        tracing::info!(
                            kind = intent.kind,
                            reason = ?other.map(|reply| reply.map(|read| read.map(|_| ()))),
                            "native rewrite deferred: the disk authority could not be read"
                        );
                        return Err(make_refusal(
                            self,
                            NativeRewriteRefusalBranch::DiskReadFailed,
                            None,
                            true,
                            cause,
                        ));
                    }
                };
                let disk_generation = read
                    .checkpoint
                    .as_ref()
                    .map(|checkpoint| checkpoint.record.generation);
                let known =
                    self.state.native.checkpoint.as_ref().map(|checkpoint| &checkpoint.bytes);
                if read.checkpoint.as_ref().map(|checkpoint| &checkpoint.bytes) != known {
                    // A landed projection can stay pending for as long as no Selected turn
                    // registers; reconcile it here so the rewrite does not defer forever.
                    if !reconciled && self.state.native.pending_projection.is_some() {
                        reconciled = true;
                        let tail = before[intent.base_len..].to_vec();
                        let result = self.reconcile_native_projection().await;
                        let conversation = &self.state.conversation;
                        let rebased = conversation.len().checked_sub(tail.len());
                        if result.is_ok()
                            && self.state.native.pending_projection.is_none()
                            && intent.compaction
                            && let Some(base_len) = rebased
                            && history_boundary(&conversation[base_len..]).ok()
                                == history_boundary(&tail).ok()
                            && let Ok(base_boundary) = history_boundary(&conversation[..base_len])
                        {
                            tracing::info!(
                                kind = intent.kind,
                                "native rewrite retried on the reconciled history"
                            );
                            intent.base_len = base_len;
                            intent.base_boundary = base_boundary;
                            continue;
                        }
                        tracing::info!(
                            kind = intent.kind,
                            ?result,
                            "native rewrite dropped: the pending projection was reconciled under it"
                        );
                        return Err(make_refusal(
                            self,
                            NativeRewriteRefusalBranch::PendingProjectionReconciled,
                            disk_generation,
                            true,
                            result.err(),
                        ));
                    }
                    tracing::info!(
                        kind = intent.kind,
                        "native rewrite deferred: the disk authority is not the one memory knows"
                    );
                    return Err(make_refusal(
                        self,
                        NativeRewriteRefusalBranch::DiskAuthorityMismatch,
                        disk_generation,
                        true,
                        None,
                    ));
                }
                // kp-wedge (B_anchor): the first compound CASes on the legacy head memory knows,
                // not on whichever head the read found (formal's WedgeFix CasOK: Disk = mak).
                if let Some(anchor) = self
                    .state
                    .native
                    .checkpoint
                    .as_ref()
                    .and_then(|checkpoint| checkpoint.rewrite_anchor())
                    && read
                        .checkpoint
                        .as_ref()
                        .and_then(|checkpoint| checkpoint.rewrite_anchor())
                        != Some(anchor)
                {
                    tracing::info!(
                        kind = intent.kind,
                        "native rewrite deferred: the disk's legacy head is not the one memory knows"
                    );
                    return Err(make_refusal(
                        self,
                        NativeRewriteRefusalBranch::LegacyAnchorMismatch,
                        disk_generation,
                        true,
                        None,
                    ));
                }
                match &read.checkpoint {
                    Some(checkpoint) => match checkpoint.prepare_rewrite_from(before_file.clone(), &disk_before, &after) {
                        Ok(write) => Some(write),
                        Err(reason) => {
                            tracing::warn!(kind = intent.kind, ?reason, "native rewrite deferred: compound refused");
                            return Err(make_refusal(
                                self,
                                NativeRewriteRefusalBranch::CompoundRefused,
                                disk_generation,
                                true,
                                Some(reason),
                            ));
                        }
                    },
                    None => None,
                }
            } else {
                None
            };
            // kp-wedge item 2: the storage decides a plain rewrite under a legacy head from the
            // disk (formal's `stalehead`); memory sends no flag.
            let Ok(rewrite) = NativeHistoryRewrite::with_before(before_file, &after, write.clone()) else {
                return Err(make_refusal(
                    self,
                    NativeRewriteRefusalBranch::RewriteBuildFailed,
                    None,
                    compound_route,
                    None,
                ));
            };
            // Ruling A: a strip intent has the storage write the durable pre-strip copy first.
            let rewrite = rewrite.with_pre_strip_backup(intent.strip_backup);
            if matches!(
                intent.kind,
                "image_strip" | "switch_projection" | "model_bound_strip"
            ) && let Err(reason) = self
                .try_invalidate_content_latch_for_inplace_mutation("rewrite_invalidate")
                .await
            {
                return Err(make_refusal(
                    self,
                    NativeRewriteRefusalBranch::CommitRefused,
                    None,
                    compound_route,
                    Some(reason),
                ));
            }
            let write_limit = std::time::Duration::from_secs(5);
            let write_started = tokio::time::Instant::now();
            let acknowledged = tokio::time::timeout(
                write_limit,
                self.persistence.persist_native_rewrite_and_ack(rewrite.clone()),
            )
            .await;
            if acknowledged.is_err() {
                self.record_native_timeout("rewrite_write", write_limit, write_started);
            }
            let commit_refused_cause = match &acknowledged {
                Ok(Ok(Err(reason))) => Some(*reason),
                _ => None,
            };
            let landed = match acknowledged {
                Ok(Ok(Ok(()))) => Some(true),
                // Refused before any write: the CAS on the authority, or a pre-strip copy that
                // could not be made durable (formal kp-wedge b2: failed directly, no read).
                Ok(Ok(Err(NativeUnavailable::StaleHistory | NativeUnavailable::BackupNotDurable))) => {
                    Some(false)
                }
                _ => self.native_rewrite_landed(&rewrite).await,
            };
            match landed {
                Some(true) => {}
                Some(false) => {
                    tracing::info!(kind = intent.kind, "native rewrite deferred: the rewrite did not commit");
                    return Err(make_refusal(
                        self,
                        NativeRewriteRefusalBranch::CommitRefused,
                        None,
                        compound_route,
                        commit_refused_cause,
                    ));
                }
                None => {
                    // The write may still land after both deadlines (formal's LATE): fail native
                    // closed and keep the rewrite so the FIFO-barriered reload can adopt it (C3)
                    // if it lands, or recover if it did not land (C2). Never overwrite an earlier
                    // known-bad latch (`fail_native_io` preserves it and keeps `clearable = false`).
                    tracing::error!(
                        kind = intent.kind,
                        "native rewrite outcome unknown: native history fails closed"
                    );
                    self.state.native.timed_out_rewrite = Some(NativeTimedOutRewrite {
                        intent,
                        before_len: before.len(),
                        before_boundary: history_boundary(&before).ok(),
                        after,
                        rewrite,
                    });
                    self.fail_native_io(NativeUnavailable::Indeterminate, true);
                    return Err(make_refusal(
                        self,
                        NativeRewriteRefusalBranch::OutcomeUnknown,
                        None,
                        compound_route,
                        Some(NativeUnavailable::Indeterminate),
                    ));
                }
            }
            self.state.native.timed_out_rewrite = None;
            if let Some(write) = write {
                self.install_native_checkpoint(Some(write.checkpoint));
            }
            if matches!(
                intent.kind,
                "image_strip" | "switch_projection" | "model_bound_strip"
            ) {
                self.invalidate_content_latch_digests_on_inplace_mutation();
                let _ = self
                    .persist_native_content_latch_if_needed("rewrite_invalidate")
                    .await;
            }
            self.install_rewritten_conversation(after, intent.compaction, intent.reseed);
            return Ok(());
        }
    }

    /// After an unacknowledged rewrite, whether it is on disk; `None` when that is unknown.
    async fn native_rewrite_landed(
        &mut self,
        rewrite: &crate::persistence::native::NativeHistoryRewrite,
    ) -> Option<bool> {
        let limit = std::time::Duration::from_secs(5);
        let started = tokio::time::Instant::now();
        let reply = tokio::time::timeout(limit, self.persistence.read_native_reconcile()).await;
        if reply.is_err() {
            self.record_native_timeout("rewrite_reconcile_read", limit, started);
            return None;
        }
        let Ok(Ok(Ok(read))) = reply else {
            return None;
        };
        Some(match &rewrite.write {
            Some(write) => read.authority.as_deref() == Some(write.authority_bytes.as_ref()),
            None => read.chat == rewrite.image_bytes,
        })
    }

    /// Memory takes a committed rewrite; a compaction or a full replace also reseeds token totals.
    pub(super) fn install_rewritten_conversation(
        &mut self,
        items: Vec<ConversationItem>,
        compaction: bool,
        reseed: bool,
    ) {
        self.snapshot_turn_slice();
        if compaction && let Some(cap) = &mut self.state.turn_capture {
            cap.compaction_occurred = true;
        }
        let base_estimate = super::state::estimate_conversation_tokens(&items);
        let estimated_tokens = reseed.then(|| self.reseed_total_tokens(base_estimate));
        let ends_before = self.unsettled_end_snapshot();
        self.state.conversation = items;
        self.retarget_unsettled_primary_ends(ends_before);
        // The chat file now holds the canonical image (kp-wedge item 1).
        self.state.native.loaded_pin = None;
        self.state.native.load_disk_baseline = None;
        if !self.state.native.load_synthesized_tool_call_ids.is_empty() {
            let present_tool_results: std::collections::HashSet<&str> = self
                .state
                .conversation
                .iter()
                .filter_map(|item| match item {
                    ConversationItem::ToolResult(result) => Some(result.tool_call_id.as_str()),
                    _ => None,
                })
                .collect();
            self.state
                .native
                .load_synthesized_tool_call_ids
                .retain(|id| present_tool_results.contains(id.as_str()));
        }
        if compaction {
            self.state.native.unsettled_primary_commits.clear();
        }
        self.note_native_history_change();
        if let Some(estimated_tokens) = estimated_tokens {
            self.state.estimated_tokens_since_model = 0;
            self.state.total_tokens = estimated_tokens;
            self.state.estimate_at_last_response = base_estimate;
        }
        self.rebase_turn_capture_offset();
        self.send_event(ChatStateEvent::ConversationReset {
            new_len: self.state.conversation.len(),
        });
        if let Some(total_tokens) = estimated_tokens {
            self.send_event(ChatStateEvent::TokensUpdated { total_tokens });
        }
    }

    pub(super) async fn bootstrap_native_history(&mut self) {
        use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
        let limit = self.native_timeouts().bootstrap_read;
        let started = tokio::time::Instant::now();
        let result = tokio::time::timeout(limit, self.persistence.read_native_history()).await;
        if result.is_err() {
            self.record_native_timeout("bootstrap_read", limit, started);
        }
        match result {
            Ok(Ok(Ok(read))) => {
                if let Some(checkpoint) = &read.checkpoint
                    && let Err(reason) = checkpoint.matches_history(&self.state.conversation)
                {
                    self.record_native_refusal(
                        "bootstrap_read",
                        "history_mismatch",
                        Some(reason),
                    );
                    self.fail_native_known_bad(reason, false);
                }
                self.state.native.lineage = Some(read.lineage);
                self.install_native_checkpoint(read.checkpoint);
                self.raise_native_generation_floors();
                let _ = self.load_persisted_native_content_latch("bootstrap_read").await;
                let _ = self
                    .persist_native_content_latch_if_needed("bootstrap_read")
                    .await;
                // n17: snapshot the owner-less Pending primaries once, before any lease exists,
                // and reject them before the kp-port-b load pass.
                self.state.native.orphan_primaries = self
                    .state
                    .native
                    .checkpoint
                    .as_ref()
                    .map(|checkpoint| checkpoint.pending_primary_keys())
                    .unwrap_or_default();
                self.apply_native_orphan_primary_rejects(false).await;
                self.reconcile_rejected_primary_slices_from_disk(false).await;
                // kp-port-b load pass; with no bound build yet this is Inactive.
                self.apply_native_load_cancels(false);
            }
            Ok(Ok(Err(reason))) => {
                self.record_native_refusal("bootstrap_read", "read_error", Some(reason));
                self.fail_native_io(reason, Self::is_clearable_io_reason(reason));
                let _ = self.load_persisted_native_content_latch("bootstrap_read").await;
            }
            Ok(Err(_)) => {
                self.record_native_refusal(
                    "bootstrap_read",
                    "reply_dropped",
                    Some(NativeUnavailable::Indeterminate),
                );
                self.fail_native_io(NativeUnavailable::Indeterminate, true);
                let _ = self.load_persisted_native_content_latch("bootstrap_read").await;
            }
            Err(_) => {
                self.record_native_refusal(
                    "bootstrap_read",
                    "timeout",
                    Some(NativeUnavailable::Indeterminate),
                );
                self.fail_native_io(NativeUnavailable::Indeterminate, true);
                let _ = self.load_persisted_native_content_latch("bootstrap_read").await;
            }
        }
    }

    pub(super) fn begin_native_capture(
        &mut self,
        lineage: String,
        request: String,
        turn: u64,
        inputs: Option<
            std::sync::Arc<
                xai_grok_sampling_types::conversation::native_search_history::NativeEligibleInputs,
            >,
        >,
        publication: crate::persistence::native::NativePrimaryPublication,
    ) -> Result<
        xai_grok_sampling_types::conversation::native_search_history::NativeCaptureLease,
        xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
    > {
        use xai_grok_sampling_types::conversation::native_search_history::*;
        if let Some(reason) = self.state.native.unavailable {
            self.record_native_refusal("begin_capture", "native_unavailable", Some(reason));
            return Err(reason);
        }
        if self.state.native.reload_after_reject {
            // q2: memory may lag the disk; do not CAS a capture on it.
            self.record_native_refusal(
                "begin_capture",
                "reload_pending",
                Some(NativeUnavailable::Indeterminate),
            );
            return Err(NativeUnavailable::Indeterminate);
        }
        self.state
            .native
            .leases
            .retain(|_, owner| owner.admitted || !owner.capability.is_finished());
        let active_leases = &self.state.native.leases;
        self.state
            .native
            .lease_prior_codex_digests
            .retain(|ordinal, _| active_leases.contains_key(ordinal));
        if lineage.is_empty()
            || request.is_empty()
            || self.state.native.lineage.as_deref() != Some(&lineage)
        {
            self.record_native_refusal(
                "begin_capture",
                "lineage_mismatch",
                Some(NativeUnavailable::StaleHistory),
            );
            return Err(NativeUnavailable::StaleHistory);
        }
        if self
            .state
            .native
            .leases
            .values()
            .any(|lease| lease.capability.request() == request)
        {
            self.record_native_refusal(
                "begin_capture",
                "duplicate_request",
                Some(NativeUnavailable::ConflictingObservation),
            );
            return Err(NativeUnavailable::ConflictingObservation);
        }
        if let Some(checkpoint) = &self.state.native.checkpoint
            && let Err(reason) = checkpoint.matches_history(&self.state.conversation)
        {
            self.record_native_refusal("begin_capture", "history_mismatch", Some(reason));
            return Err(reason);
        }
        let metadata = serde_json::json!({"lineage":lineage,"request":request,"turn":turn});
        let bytes = encode_native(&metadata, NATIVE_CONTROL_BYTES)?.len() as u64;
        let controls = self.state.native.leases.values().try_fold(bytes, |total, lease| {
            let metadata = serde_json::json!({"lineage":lease.capability.lineage(),"request":lease.capability.request(),"turn":lease.capability.turn()});
            let size = native_encoded_len(&metadata, NATIVE_CONTROL_BYTES)?;
            NativeResource::ControlBytes.admit(total, size)
        })?;
        if controls > NATIVE_CONTROL_BYTES {
            self.record_native_refusal(
                "begin_capture",
                "control_capacity",
                Some(NativeUnavailable::Capacity),
            );
            return Err(NativeUnavailable::Capacity);
        }
        let Some(ordinal) = self.state.native.next_lease.checked_add(1) else {
            self.record_native_refusal(
                "begin_capture",
                "lease_capacity",
                Some(NativeUnavailable::Capacity),
            );
            return Err(NativeUnavailable::Capacity);
        };
        let probe = NativeCaptureLease::issue(
            lineage.clone(),
            request.clone(),
            turn,
            ordinal,
            NATIVE_SOURCE_BYTES,
        );
        let (available, copies, minimum) =
            if publication == crate::persistence::native::NativePrimaryPublication::Deferred {
                crate::persistence::native::NativeCheckpoint::capture_allocation_primary(
                    self.state.native.checkpoint.as_deref(),
                    &probe,
                    &self.state.conversation,
                    inputs.as_deref(),
                )?
            } else {
                crate::persistence::native::NativeCheckpoint::capture_allocation_with_identity(
                    self.state.native.checkpoint.as_deref(),
                    &probe,
                    &self.state.conversation,
                    inputs.as_deref(),
                )?
            };
        let reserved = match self
            .state
            .native
            .leases
            .values()
            .filter(|lease| !lease.capability.is_finished() && !lease.capability.is_unavailable())
            .try_fold(0u64, |total, lease| {
                total
                    .checked_add(lease.reserved_bytes)
                    .ok_or(NativeUnavailable::Capacity)
            }) {
            Ok(reserved) => reserved,
            Err(reason) => {
                self.record_native_refusal("begin_capture", "reservation_capacity", Some(reason));
                return Err(reason);
            }
        };
        let Some(ceiling) = available
            .checked_sub(reserved)
            .filter(|bytes| *bytes > controls)
        else {
            self.record_native_refusal(
                "begin_capture",
                "reservation_capacity",
                Some(NativeUnavailable::Capacity),
            );
            return Err(NativeUnavailable::Capacity);
        };
        let lease = NativeCaptureLease::issue(lineage, request, turn, ordinal, ceiling);
        lease.reserve(bytes)?;
        lease.fund_generations(copies, minimum)?;
        self.state.native.next_lease = ordinal;
        let prior_codex_digests = self.snapshot_prior_codex_raw_digests();
        self.state
            .native
            .lease_prior_codex_digests
            .insert(ordinal, prior_codex_digests);
        self.state.native.leases.insert(
            ordinal,
            crate::persistence::native::NativeActorLease {
                capability: lease.clone(),
                pending: Vec::new(),
                admitted: false,
                reserved_bytes: ceiling,
                inputs,
                publication,
                primary_pending: None,
                primary_decision: None,
                capture_failure: None,
                unsettled_primary_commit: None,
                passive_commit_attempted: false,
                origin: None,
                receipt: None,
            },
        );
        Ok(lease)
    }

    pub(super) fn admit_producing_origin(
        &mut self,
        request: &str,
        lease: &xai_grok_sampling_types::conversation::native_search_history::NativeCaptureLease,
        origin: serde_json::Value,
    ) -> Result<
        (),
        xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
    > {
        use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
        crate::persistence::native::known_producing_origin(&origin)?;
        let owner = self
            .state
            .native
            .leases
            .get_mut(&lease.ordinal())
            .ok_or(NativeUnavailable::StaleHistory)?;
        if request != lease.request() || !owner.capability.same_lease(lease) {
            return Err(NativeUnavailable::StaleHistory);
        }
        if owner.origin.is_some() {
            return Err(NativeUnavailable::ConflictingObservation);
        }
        owner.origin = Some(origin);
        Ok(())
    }

    pub(super) fn admit_qualification_receipt(
        &mut self,
        request: &str,
        lease: &xai_grok_sampling_types::conversation::native_search_history::NativeCaptureLease,
        receipt: String,
    ) -> Result<
        (),
        xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
    > {
        use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
        crate::persistence::native::approved_receipt_id(&receipt)?;
        let owner = self
            .state
            .native
            .leases
            .get_mut(&lease.ordinal())
            .ok_or(NativeUnavailable::StaleHistory)?;
        if request != lease.request() || !owner.capability.same_lease(lease) {
            return Err(NativeUnavailable::StaleHistory);
        }
        if owner.receipt.is_some() {
            return Err(NativeUnavailable::ConflictingObservation);
        }
        owner.receipt = Some(receipt);
        Ok(())
    }

    pub(super) async fn append_native_evidence(
        &mut self,
        request: String,
        lease: xai_grok_sampling_types::conversation::native_search_history::NativeCaptureLease,
        event: xai_grok_sampling_types::conversation::native_search_history::NativeEvidenceEvent,
    ) -> Result<
        crate::persistence::native::NativeAppendAck,
        xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
    > {
        use crate::persistence::native::{NativeAppendAck, NativeCheckpoint, NativeWrite, digest};
        use xai_grok_sampling_types::conversation::native_search_history::*;
        let native_timeouts = self.native_timeouts();
        let owner = self
            .state
            .native
            .leases
            .get_mut(&lease.ordinal())
            .ok_or(NativeUnavailable::StaleHistory)?;
        if request != lease.request()
            || !owner.capability.same_lease(&lease)
            || self.state.native.lineage.as_deref() != Some(lease.lineage())
        {
            return Err(NativeUnavailable::StaleHistory);
        }
        let NativeEvidenceEvent::Attempt(attempt) = event else {
            lease.finish();
            if owner.admitted {
                owner.inputs = None;
            }
            if !owner.admitted {
                if owner.capture_failure.is_none() {
                    self.state.native.leases.remove(&lease.ordinal());
                    self.state
                        .native
                        .lease_prior_codex_digests
                        .remove(&lease.ordinal());
                } else {
                    // The lease stays so the status query can still read its capture
                    // failure, but a finished lease rejects every later attempt, so its
                    // buffered attempts can never be published. Keeping them would make
                    // `native_source_unretained` true and refuse compaction, for good
                    // under a known-bad latch that stops begin from collecting the lease.
                    owner.pending.clear();
                }
            }
            return Ok(NativeAppendAck::Released);
        };
        let encoded = match encode_native(attempt.as_ref(), NATIVE_RESPONSE_BYTES) {
            Ok(encoded) => encoded,
            Err(reason) => {
                Self::record_lease_capture_failure(&mut owner.capture_failure, reason);
                return Err(reason);
            }
        };
        let observation_digest = digest(&encoded);
        if let Some(checkpoint) = &self.state.native.checkpoint
            && let Some(old) = checkpoint.ledger.observations.iter().find(|old| {
                old.request == request
                    && old.lease == lease.ordinal()
                    && old.attempt == attempt.attempt
            })
        {
            if old.digest == observation_digest {
                return Ok(NativeAppendAck::Unchanged);
            }
            Self::record_lease_capture_failure(
                &mut owner.capture_failure,
                NativeUnavailable::ConflictingObservation,
            );
            lease.unavailable(NativeUnavailable::ConflictingObservation);
            return Err(NativeUnavailable::ConflictingObservation);
        }
        if lease.is_finished() {
            return Err(NativeUnavailable::StaleHistory);
        }
        if let Some(old) = owner
            .pending
            .iter()
            .find(|old| old.attempt == attempt.attempt)
        {
            let old_encoded = match encode_native(old.as_ref(), NATIVE_RESPONSE_BYTES) {
                Ok(encoded) => encoded,
                Err(reason) => {
                    Self::record_lease_capture_failure(&mut owner.capture_failure, reason);
                    return Err(reason);
                }
            };
            if old_encoded == encoded {
                return Ok(NativeAppendAck::Unchanged);
            }
            Self::record_lease_capture_failure(
                &mut owner.capture_failure,
                NativeUnavailable::ConflictingObservation,
            );
            lease.unavailable(NativeUnavailable::ConflictingObservation);
            return Err(NativeUnavailable::ConflictingObservation);
        }
        // Guard pre-issued leases against writing under an active unavailable latch or pending
        // reload: never bypass known-bad states or overwrite them with Indeterminate (Finding 1/3).
        // Formal N2 / G3-L2: if an admitted response arrives under an active latch/reload before
        // its content is checked, record its unchecked-response cause into `content_latch`
        // (without altering the active reason classification) so manual `/compact` cannot clear
        // while that response stays retained. When the active latch is a clearable `Indeterminate`
        // (or `reload_after_reject` with no known-bad latch), preserve `unavailable_clearable =
        // true` so same-process automatic reload recovery can clear it, remove the sidecar, and
        // settle any pending primary via C4 instead of wedging.
        // Formal G3-L1b (accepted residual): a crash, or a sidecar persist that keeps failing,
        // between latching in memory here (`capture_pre_latch`) and the sidecar ack below boots
        // clear on restart with retained content. No write-ahead marker is written at lease
        // admission (EL decision: avoids an fsync'd write per admitted turn on fleet storage).
        if let Some(reason) = self.state.native.unavailable {
            Self::record_lease_capture_failure(&mut owner.capture_failure, reason);
            let record_unchecked = attempt.admitted || owner.admitted;
            let mut unchecked_attempts = Vec::new();
            if record_unchecked {
                unchecked_attempts = owner.pending.clone();
                unchecked_attempts.push(attempt);
            }
            lease.unavailable(reason);
            if record_unchecked {
                let cause = if matches!(
                    reason,
                    NativeUnavailable::Capacity | NativeUnavailable::UnsupportedVersion
                ) {
                    None
                } else {
                    Self::build_unchecked_response_cause(&lease, &unchecked_attempts)
                };
                let prior_codex = self
                    .state
                    .native
                    .lease_prior_codex_digests
                    .get(&lease.ordinal())
                    .cloned();
                if self.state.native.unavailable_clearable && Self::is_clearable_io_reason(reason) {
                    self.fail_native_clearable_with_cause_and_prior(
                        reason,
                        false,
                        cause,
                        true,
                        prior_codex,
                        true,
                    );
                } else {
                    self.fail_native_known_bad_with_options(
                        reason,
                        false,
                        cause,
                        true,
                        prior_codex,
                        true,
                    );
                }
                let _ = self
                    .persist_native_content_latch_if_needed("capture_pre_latch")
                    .await;
            }
            return Err(reason);
        }
        if self.state.native.reload_after_reject {
            Self::record_lease_capture_failure(
                &mut owner.capture_failure,
                NativeUnavailable::Indeterminate,
            );
            let record_unchecked = attempt.admitted || owner.admitted;
            let mut unchecked_attempts = Vec::new();
            if record_unchecked {
                unchecked_attempts = owner.pending.clone();
                unchecked_attempts.push(attempt);
            }
            if record_unchecked {
                let cause = Self::build_unchecked_response_cause(&lease, &unchecked_attempts);
                let prior_codex = self
                    .state
                    .native
                    .lease_prior_codex_digests
                    .get(&lease.ordinal())
                    .cloned();
                self.fail_native_clearable_with_cause_and_prior(
                    NativeUnavailable::Indeterminate,
                    true,
                    cause,
                    true,
                    prior_codex,
                    true,
                );
                let _ = self
                    .persist_native_content_latch_if_needed("capture_pre_latch")
                    .await;
            }
            return Err(NativeUnavailable::Indeterminate);
        }
        if !attempt.admitted && !owner.admitted {
            let Some(pending_bytes) =
                owner
                    .pending
                    .iter()
                    .try_fold(encoded.len() as u64, |total, item| {
                        total.checked_add(
                            encode_native(item.as_ref(), NATIVE_RESPONSE_BYTES)
                                .ok()?
                                .len() as u64,
                        )
                    })
            else {
                Self::record_lease_capture_failure(
                    &mut owner.capture_failure,
                    NativeUnavailable::Capacity,
                );
                return Err(NativeUnavailable::Capacity);
            };
            if pending_bytes > NATIVE_CONTROL_BYTES {
                Self::record_lease_capture_failure(
                    &mut owner.capture_failure,
                    NativeUnavailable::Capacity,
                );
                return Err(NativeUnavailable::Capacity);
            }
            owner.pending.push(attempt);
            return Ok(NativeAppendAck::Unchanged);
        }
        let mut attempts = owner.pending.clone();
        attempts.push(attempt);
        let previous_generation = self
            .state
            .native
            .checkpoint
            .as_ref()
            .map_or(0, |p| p.record.generation);
        let inputs = if attempts
            .last()
            .is_some_and(|attempt| attempt.status == NativeResponseStatus::Accepted)
        {
            owner.inputs.take()
        } else {
            owner.inputs.clone()
        };
        let producing_origin = owner.origin.clone();
        let producing_receipt = owner.receipt.clone();
        let candidate = match NativeCheckpoint::append_with_publication(
            self.state.native.checkpoint.as_deref(),
            &lease,
            &attempts,
            &self.state.conversation,
            inputs.as_deref(),
            owner.publication,
            producing_origin.as_ref(),
            producing_receipt.as_deref(),
        ) {
            Ok(candidate) => {
                owner.admitted = true;
                owner.pending.clear();
                std::sync::Arc::new(candidate)
            }
            Err(reason) => {
                Self::record_lease_capture_failure(&mut owner.capture_failure, reason);
                lease.unavailable(reason);
                // Formal N2 (Option b): `append_with_publication` may fail a disk-relation check
                // (`validate`, `matches_history`, lineage) before verifying the response's content.
                // Keep the `DiskRelation` reason classification unchanged, while still recording
                // the unchecked response as a content cause (or `Unknown` if unbuildable) so
                // manual `/compact` cannot clear while the unchecked response remains retained.
                let cause = if matches!(
                    reason,
                    NativeUnavailable::Capacity | NativeUnavailable::UnsupportedVersion
                ) {
                    None
                } else {
                    Self::build_unchecked_response_cause(&lease, &attempts)
                };
                let prior_codex = self
                    .state
                    .native
                    .lease_prior_codex_digests
                    .get(&lease.ordinal())
                    .cloned();
                self.record_native_refusal("capture_build", "checkpoint_refused", Some(reason));
                // Formal G3-L1b (accepted residual): a crash, or a sidecar persist that keeps
                // failing, between latching in memory here (`capture_build`) and the sidecar ack
                // below boots clear on restart with retained content. No write-ahead marker is
                // written at lease admission (EL decision: avoids an fsync'd write per turn).
                self.fail_native_known_bad_with_options(
                    reason,
                    false,
                    cause,
                    true,
                    prior_codex,
                    true,
                );
                let _ = self
                    .persist_native_content_latch_if_needed("capture_build")
                    .await;
                return Err(reason);
            }
        };
        let expected_digest = digest(&candidate.bytes);
        let transaction = format!(
            "{}:{}:{}",
            lease.request(),
            lease.ordinal(),
            candidate.record.generation
        );
        let write = NativeWrite {
            previous_generation,
            transaction: transaction.clone(),
            checkpoint: candidate.clone(),
        };
        let limit = native_timeouts.capture_write;
        let started = tokio::time::Instant::now();
        let result = tokio::time::timeout(
            limit,
            if self
                .state
                .native
                .checkpoint
                .as_ref()
                .is_some_and(|checkpoint| checkpoint.compound_lineage)
            {
                self.persistence.persist_native_checkpoint_and_ack(
                    write,
                    crate::persistence::native::NativePendingProtection::default(),
                )
            } else {
                self.persistence.persist_native_generation_and_ack(write)
            },
        )
        .await;
        if result.is_err() {
            super::warn_native_timeout("capture_write", limit, started);
            self.state.native.last_timeout_site = Some("capture_write");
            let _ = self.event_tx.send(ChatStateEvent::NativeHistoryTimeout {
                site: "capture_write",
                limit_ms: u64::try_from(limit.as_millis()).unwrap_or(u64::MAX),
                elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            });
        }
        match result {
            Ok(Ok(Ok(NativeAppendAck::Applied { generation, digest })))
                if generation == candidate.record.generation && digest == expected_digest =>
            {
                let copies = candidate
                    .record
                    .source
                    .byte_len
                    .max(candidate.record.active.byte_len)
                    .max(candidate.record.ledger.byte_len)
                    .max(candidate.bytes.len() as u64);
                // The write is acknowledged, so the disk is already at this generation. An error
                // in either step below must not return with memory behind the disk and the actor
                // still available (n17): fail native history closed, as the arms below do.
                let installed = lease
                    .limit_generations(candidate.available_capture_bytes().unwrap_or(0), copies)
                    .and_then(|()| {
                        #[cfg(test)]
                        if let Some(reason) = FAIL_AFTER_CAPTURE_ACK.with(std::cell::Cell::take) {
                            return Err(reason);
                        }
                        candidate.pending_primary(&lease, &attempts, &self.state.conversation)
                    });
                match installed {
                    Ok(pending) => {
                        owner.primary_pending = pending;
                        if owner
                            .capture_failure
                            .is_some_and(Self::is_clearable_io_reason)
                        {
                            owner.capture_failure = None;
                        }
                    }
                    Err(reason) => {
                        tracing::warn!(
                            site = "capture_install",
                            ?reason,
                            generation = candidate.record.generation,
                            "native capture write acknowledged but not installed; native history fails closed"
                        );
                        self.record_native_refusal(
                            "capture_install",
                            "post_ack_install_failed",
                            Some(reason),
                        );
                        // C6: disk already advanced to `candidate.record.generation`, so reload
                        // disk for compaction, but NEVER clear `unavailable` (even for
                        // `Indeterminate` — preserves `InstallFailClosed`).
                        if let Some(owner) = self.state.native.leases.get_mut(&lease.ordinal()) {
                            Self::record_lease_capture_failure(&mut owner.capture_failure, reason);
                        }
                        let cause = Self::build_content_latch_cause(reason, &lease, &attempts);
                        let prior_codex = self
                            .state
                            .native
                            .lease_prior_codex_digests
                            .get(&lease.ordinal())
                            .cloned();
                        // Formal G3-L1b (accepted residual): a crash, or a sidecar persist that
                        // keeps failing, between latching in memory here (`capture_install`) and
                        // the sidecar ack below boots clear on restart with retained content.
                        self.fail_native_known_bad_with_options(
                            reason,
                            true,
                            cause,
                            false,
                            prior_codex,
                            true,
                        );
                        let _ = self
                            .persist_native_content_latch_if_needed("capture_install")
                            .await;
                        lease.unavailable(reason);
                        return Err(reason);
                    }
                }
                self.install_native_checkpoint(Some(Self::anchor_on_legacy_head(
                    candidate,
                    &transaction,
                )));
                Ok(NativeAppendAck::Applied { generation, digest })
            }
            Ok(Ok(Err(reason))) => {
                self.record_native_refusal("capture_write", "write_error", Some(reason));
                if let Some(owner) = self.state.native.leases.get_mut(&lease.ordinal()) {
                    Self::record_lease_capture_failure(&mut owner.capture_failure, reason);
                }
                let cause = Self::build_content_latch_cause(reason, &lease, &attempts);
                let prior_codex = self
                    .state
                    .native
                    .lease_prior_codex_digests
                    .get(&lease.ordinal())
                    .cloned();
                // Formal G3-L1b (accepted residual): a crash, or a sidecar persist that keeps
                // failing, between latching in memory here (`capture_write`) and the sidecar ack
                // below boots clear on restart with retained content.
                self.fail_native_io_with_cause_and_prior(reason, true, cause, prior_codex);
                let _ = self
                    .persist_native_content_latch_if_needed("capture_write")
                    .await;
                lease.unavailable(reason);
                Err(reason)
            }
            other => {
                let branch = match other {
                    Ok(Ok(Ok(_))) => "mismatched_ack",
                    Ok(Err(_)) => "reply_dropped",
                    Err(_) => "timeout",
                    Ok(Ok(Err(_))) => unreachable!(),
                };
                self.record_native_refusal(
                    "capture_write",
                    branch,
                    Some(NativeUnavailable::Indeterminate),
                );
                if let Some(owner) = self.state.native.leases.get_mut(&lease.ordinal()) {
                    Self::record_lease_capture_failure(
                        &mut owner.capture_failure,
                        NativeUnavailable::Indeterminate,
                    );
                }
                self.fail_native_io(NativeUnavailable::Indeterminate, true);
                lease.unavailable(NativeUnavailable::Indeterminate);
                Err(NativeUnavailable::Indeterminate)
            }
        }
    }

    pub(super) fn native_primary_capture_status(
        &self,
        lease: &xai_grok_sampling_types::conversation::native_search_history::NativeCaptureLease,
        expects_primary: bool,
    ) -> Result<(), xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable>
    {
        use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
        if let Some(reason) = self.state.native.unavailable {
            return Err(reason);
        }
        if self.state.native.reload_after_reject {
            return Err(NativeUnavailable::Indeterminate);
        }
        let Some(owner) = self.state.native.leases.get(&lease.ordinal()) else {
            if !expects_primary && !lease.is_unavailable() && lease.is_finished() {
                return Ok(());
            }
            return Err(if lease.is_unavailable() {
                NativeUnavailable::Indeterminate
            } else {
                NativeUnavailable::StaleHistory
            });
        };
        if !owner.capability.same_lease(lease)
            || self.state.native.lineage.as_deref() != Some(lease.lineage())
        {
            return Err(NativeUnavailable::StaleHistory);
        }
        if let Some(reason) = owner.capture_failure {
            return Err(reason);
        }
        if expects_primary && owner.primary_pending.is_none() {
            return Err(NativeUnavailable::Indeterminate);
        }
        Ok(())
    }

    pub(super) async fn resolve_native_primary(
        &mut self,
        lease: xai_grok_sampling_types::conversation::native_search_history::NativeCaptureLease,
        decision: crate::persistence::native::NativePrimaryDecision,
    ) -> Result<
        crate::persistence::native::NativeAppendAck,
        xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
    > {
        use crate::persistence::native::{
            NativeAppendAck, NativePrimaryDecision, NativePrimaryPublication, NativeWrite, digest,
        };
        use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
        let owner = self
            .state
            .native
            .leases
            .get(&lease.ordinal())
            .ok_or(NativeUnavailable::StaleHistory)?;
        if !owner.capability.same_lease(&lease)
            || self.state.native.lineage.as_deref() != Some(lease.lineage())
            || owner.publication != NativePrimaryPublication::Deferred
        {
            return Err(NativeUnavailable::StaleHistory);
        }
        if let Some(previous) = owner.primary_decision {
            return if previous == decision {
                Ok(NativeAppendAck::Unchanged)
            } else {
                Err(NativeUnavailable::ConflictingObservation)
            };
        }
        let pending = owner.primary_pending.clone();
        let capture_failure = owner.capture_failure;
        let refusal = self.state.native.unavailable.or_else(|| {
            self.state
                .native
                .reload_after_reject
                .then_some(NativeUnavailable::Indeterminate)
        });
        if let Some(reason) = refusal {
            let mut recorded_pending = None;
            if let Some(owner) = self.state.native.leases.get_mut(&lease.ordinal()) {
                if let Some(pending) = owner.primary_pending.take() {
                    let key = (
                        owner.capability.request().to_owned(),
                        lease.ordinal(),
                        pending.attempt(),
                    );
                    if !self.state.native.orphan_primaries.contains(&key) {
                        self.state.native.orphan_primaries.push(key);
                    }
                    if decision == NativePrimaryDecision::Committed {
                        recorded_pending = Some(pending);
                    }
                } else if decision == NativePrimaryDecision::Committed {
                    owner.passive_commit_attempted = true;
                }
                owner.inputs = None;
            }
            if let Some(pending) = recorded_pending {
                self.stage_unsettled_primary_commit(lease.request(), lease.ordinal(), &pending);
            }
            lease.unavailable(reason);
            return Err(reason);
        }
        let Some(pending) = pending else {
            if decision == NativePrimaryDecision::Committed
                && let Some(owner) = self.state.native.leases.get_mut(&lease.ordinal())
            {
                owner.passive_commit_attempted = true;
            }
            return Err(capture_failure.unwrap_or(NativeUnavailable::StaleHistory));
        };
        if decision == NativePrimaryDecision::Committed && !pending.authorized() {
            return Err(NativeUnavailable::Cancelled);
        }
        let previous = self
            .state
            .native
            .checkpoint
            .as_ref()
            .ok_or(NativeUnavailable::StaleHistory)?;
        let candidate = match previous.resolve_primary(&pending, decision, &self.state.conversation)
        {
            Ok(candidate) => std::sync::Arc::new(candidate),
            Err(reason) => return Err(reason),
        };
        let expected_digest = digest(&candidate.bytes);
        let transaction = format!(
            "primary:{}:{}:{}:{}",
            lease.request(),
            lease.ordinal(),
            pending.attempt(),
            pending.occurrence()
        );
        let write = NativeWrite {
            previous_generation: previous.record.generation,
            transaction: transaction.clone(),
            checkpoint: candidate.clone(),
        };
        let limit = self.native_timeouts().primary_write;
        let started = tokio::time::Instant::now();
        let result = tokio::time::timeout(
            limit,
            if self
                .state
                .native
                .checkpoint
                .as_ref()
                .is_some_and(|checkpoint| checkpoint.compound_lineage)
            {
                self.persistence.persist_native_checkpoint_and_ack(
                    write,
                    crate::persistence::native::NativePendingProtection::default(),
                )
            } else {
                self.persistence.persist_native_generation_and_ack(write)
            },
        )
        .await;
        if result.is_err() {
            self.record_native_timeout("primary_write", limit, started);
        }
        match result {
            Ok(Ok(Ok(NativeAppendAck::Applied { generation, digest })))
                if generation == candidate.record.generation && digest == expected_digest =>
            {
                self.install_native_checkpoint(Some(Self::anchor_on_legacy_head(
                    candidate,
                    &transaction,
                )));
                let owner = self
                    .state
                    .native
                    .leases
                    .get_mut(&lease.ordinal())
                    .ok_or(NativeUnavailable::StaleHistory)?;
                owner.primary_pending = None;
                owner.inputs = None;
                owner.primary_decision = Some(decision);
                Ok(NativeAppendAck::Applied { generation, digest })
            }
            Ok(Ok(Err(reason))) => {
                self.record_native_refusal("primary_write", "write_error", Some(reason));
                if let Some(owner) = self.state.native.leases.get_mut(&lease.ordinal()) {
                    owner.primary_pending = None;
                    owner.inputs = None;
                }
                if decision == NativePrimaryDecision::Committed {
                    self.stage_unsettled_primary_commit(lease.request(), lease.ordinal(), &pending);
                }
                let cause = self.build_content_latch_cause_from_digests(
                    reason,
                    &lease,
                    pending.ordinary_digests(),
                );
                let prior_codex = self
                    .state
                    .native
                    .lease_prior_codex_digests
                    .get(&lease.ordinal())
                    .cloned();
                // Formal G3-L1b (accepted residual): a crash, or a sidecar persist that keeps
                // failing, between latching in memory here (`primary_write`) and the sidecar ack
                // below boots clear on restart with retained content.
                self.fail_native_io_with_cause_and_prior(reason, true, cause, prior_codex);
                let _ = self
                    .persist_native_content_latch_if_needed("primary_write")
                    .await;
                lease.unavailable(reason);
                Err(reason)
            }
            other => {
                let branch = match other {
                    Ok(Ok(Ok(_))) => "mismatched_ack",
                    Ok(Err(_)) => "reply_dropped",
                    Err(_) => "timeout",
                    Ok(Ok(Err(_))) => unreachable!(),
                };
                self.record_native_refusal(
                    "primary_write",
                    branch,
                    Some(NativeUnavailable::Indeterminate),
                );
                if let Some(owner) = self.state.native.leases.get_mut(&lease.ordinal()) {
                    owner.primary_pending = None;
                    owner.inputs = None;
                }
                if decision == NativePrimaryDecision::Committed {
                    self.stage_unsettled_primary_commit(lease.request(), lease.ordinal(), &pending);
                }
                self.fail_native_io(NativeUnavailable::Indeterminate, true);
                lease.unavailable(NativeUnavailable::Indeterminate);
                Err(NativeUnavailable::Indeterminate)
            }
        }
    }

    fn build_unsettled_primary_commit(
        &self,
        request: &str,
        lease: u64,
        pending: &crate::persistence::native::NativePrimaryPending,
    ) -> crate::persistence::native::UnsettledPrimaryCommit {
        use crate::persistence::native::history_boundary;
        let ordinary_digests = pending.ordinary_digests().to_vec();
        let mut tool_call_ids = Vec::new();
        if !ordinary_digests.is_empty() {
            let item_digests: Vec<Option<String>> = self
                .state
                .conversation
                .iter()
                .map(|item| {
                    history_boundary(std::slice::from_ref(item))
                        .ok()
                        .map(|boundary| boundary.digest)
                })
                .collect();
            let matches_at = |start: usize| -> bool {
                start
                    .checked_add(ordinary_digests.len())
                    .and_then(|end| item_digests.get(start..end))
                    .is_some_and(|window| {
                        window
                            .iter()
                            .zip(ordinary_digests.iter())
                            .all(|(actual, want)| actual.as_deref() == Some(want.as_str()))
                    })
            };
            let preferred = usize::try_from(pending.history_start()).ok();
            let slice_start = if let Some(start) = preferred
                && matches_at(start)
            {
                Some(start)
            } else {
                item_digests
                    .len()
                    .checked_sub(ordinary_digests.len())
                    .and_then(|max_start| (0..=max_start).rev().find(|&start| matches_at(start)))
            };
            if let Some(start) = slice_start
                && let Some(end) = start.checked_add(ordinary_digests.len())
                && let Some(slice) = self.state.conversation.get(start..end)
            {
                for item in slice {
                    if let ConversationItem::Assistant(assistant) = item {
                        for call in &assistant.tool_calls {
                            let id = call.id.as_ref();
                            if !tool_call_ids.iter().any(|existing| existing == id) {
                                tool_call_ids.push(id.to_owned());
                            }
                        }
                    }
                }
            }
        }
        crate::persistence::native::UnsettledPrimaryCommit {
            request: request.to_owned(),
            lease,
            attempt: pending.attempt(),
            history_start: pending.history_start(),
            ordinary_digests,
            tool_call_ids,
            history_end: u64::try_from(self.state.conversation.len()).unwrap_or(u64::MAX),
            committed_floor: self.unsettled_committed_floor(pending.history_start()),
        }
    }

    /// formal Q3: an entry's committed floor at build, the trusted committed boundary capped at
    /// the slice's start (an unknown boundary, usize::MAX, leaves the slice start).
    pub(super) fn unsettled_committed_floor(&self, history_start: u64) -> u64 {
        let trusted = self.state.native.checkpoint.as_ref().map_or(0, |checkpoint| {
            trusted_committed_boundary(
                &self.state.conversation,
                &checkpoint.record.history_boundary,
                "unsettled_committed_floor",
            )
        });
        u64::try_from(trusted).unwrap_or(u64::MAX).min(history_start)
    }

    /// formal item 6: memory's per-item digests before a rewrite, only while an unsettled
    /// primary entry (armed or staged on a lease) could need its slice end carried across it.
    pub(super) fn unsettled_end_snapshot(&self) -> Option<Vec<Option<String>>> {
        let any = !self.state.native.unsettled_primary_commits.is_empty()
            || self
                .state
                .native
                .leases
                .values()
                .any(|owner| owner.unsettled_primary_commit.is_some());
        any.then(|| unsettled_item_digests(&self.state.conversation))
    }

    /// formal item 6: carry every unsettled entry's slice end from the snapshot to memory's
    /// current history.
    pub(super) fn retarget_unsettled_primary_ends(&mut self, before: Option<Vec<Option<String>>>) {
        let Some(before) = before else {
            return;
        };
        let after = unsettled_item_digests(&self.state.conversation);
        let native = &mut self.state.native;
        for entry in native.unsettled_primary_commits.iter_mut().chain(
            native
                .leases
                .values_mut()
                .filter_map(|owner| owner.unsettled_primary_commit.as_mut()),
        ) {
            entry.history_start = retarget_history_start(entry.history_start, &before, &after);
            entry.history_end = retarget_history_end(entry.history_end, &before, &after);
            entry.committed_floor = retarget_committed_floor(entry.committed_floor, &before, &after);
        }
    }

    fn stage_unsettled_primary_commit(
        &mut self,
        request: &str,
        lease: u64,
        pending: &crate::persistence::native::NativePrimaryPending,
    ) {
        let entry = self.build_unsettled_primary_commit(request, lease, pending);
        if let Some(owner) = self.state.native.leases.get_mut(&lease) {
            owner.unsettled_primary_commit = Some(entry);
        }
    }

    fn arm_unsettled_primary_commit(
        &mut self,
        entry: crate::persistence::native::UnsettledPrimaryCommit,
    ) {
        if self.state.native.unsettled_primary_commits.iter().any(|old| {
            old.request == entry.request && old.lease == entry.lease && old.attempt == entry.attempt
        }) {
            return;
        }
        self.state.native.unsettled_primary_commits.push(entry);
    }

    /// Reconcile any previously failed/timed-out `Committed` primary resolutions against the
    /// settled native checkpoint:
    /// - `"Committed"` entries landed on disk and are simply dropped from tracking.
    /// - `"Rejected"` (or absent) entries did NOT land; their pushed ordinary response slice
    ///   (verified by exact per-item digest match and guaranteed not referenced by any active
    ///   checkpoint view link) is rolled back from both memory and disk via `HistoryRewrite`.
    /// - `"Pending"` entries remain queued until C4 / explicit rejection settles them.
    ///
    /// Returns `true` when all non-pending entries settled cleanly (or nothing needed rewriting),
    /// and `false` if a required rollback rewrite did not commit (leaving those entries queued).
    pub(super) async fn reconcile_unsettled_primary_commits(&mut self) -> bool {
        use crate::persistence::native::history_boundary;
        use std::collections::BTreeSet;
        if self.state.native.unsettled_primary_commits.is_empty() {
            return true;
        }
        if self.state.native.unavailable.is_some() || self.state.native.reload_after_reject {
            return false;
        }
        let Some(checkpoint) = self.state.native.checkpoint.clone() else {
            self.state.native.unsettled_primary_commits.clear();
            return true;
        };
        let mut keep_pending = Vec::new();
        let mut reconcile_entries = Vec::new();
        for entry in std::mem::take(&mut self.state.native.unsettled_primary_commits) {
            match checkpoint.primary_resolution_for(
                &entry.request,
                entry.lease,
                Some(entry.attempt),
            ) {
                Ok(Some(res)) if res == "Committed" => {
                    // Landed on disk; keep the pushed conversation items intact.
                }
                Ok(Some(res)) if res == "Pending" => {
                    keep_pending.push(entry);
                }
                Err(_) => {
                    keep_pending.push(entry);
                }
                Ok(Some(_)) | Ok(None) => {
                    reconcile_entries.push(entry);
                }
            }
        }
        if reconcile_entries.is_empty() {
            self.state.native.unsettled_primary_commits = keep_pending;
            return true;
        }
        // Settle any pre-existing pending rewrite BEFORE computing protected/item indices so
        // an earlier shift (e.g. prepended System or pruned prefix) cannot misalign `remove_indices`.
        if self.state.native.pending_rewrite.is_some() {
            // formal item 6: the entries taken above are out of the actor's list while the
            // pending rewrite settles, so carry their slice ends across it here.
            let before = unsettled_item_digests(&self.state.conversation);
            let settled = self.settle_native_rewrite().await;
            let after = unsettled_item_digests(&self.state.conversation);
            for entry in reconcile_entries.iter_mut().chain(keep_pending.iter_mut()) {
                entry.history_start =
                    retarget_history_start(entry.history_start, &before, &after);
                entry.history_end = retarget_history_end(entry.history_end, &before, &after);
                entry.committed_floor =
                    retarget_committed_floor(entry.committed_floor, &before, &after);
            }
            if !settled {
                keep_pending.extend(reconcile_entries);
                self.state.native.unsettled_primary_commits = keep_pending;
                return false;
            }
        }
        if self.state.native.unavailable.is_some() || self.state.native.reload_after_reject {
            keep_pending.extend(reconcile_entries);
            self.state.native.unsettled_primary_commits = keep_pending;
            return false;
        }
        let Some(checkpoint) = self.state.native.checkpoint.clone() else {
            self.state.native.unsettled_primary_commits = keep_pending;
            return true;
        };
        let mut protected = BTreeSet::new();
        for link in checkpoint
            .active
            .view_links
            .iter()
            .chain(checkpoint.ledger.accounting.iter())
        {
            if let Some(index) = link.view_item
                && let Ok(index) = usize::try_from(index)
            {
                protected.insert(index);
            }
        }
        let item_digests: Vec<Option<String>> = self
            .state
            .conversation
            .iter()
            .map(|item| {
                history_boundary(std::slice::from_ref(item))
                    .ok()
                    .map(|boundary| boundary.digest)
            })
            .collect();
        let mut remove_indices = BTreeSet::new();
        let matches_slice = |start: usize,
                             expected: &[String],
                             protected: &BTreeSet<usize>,
                             claimed: &BTreeSet<usize>,
                             digests: &[Option<String>]|
         -> bool {
            let Some(end) = start.checked_add(expected.len()) else {
                return false;
            };
            let Some(window) = digests.get(start..end) else {
                return false;
            };
            for (offset, (actual, want)) in window.iter().zip(expected.iter()).enumerate() {
                let idx = start + offset;
                if protected.contains(&idx)
                    || claimed.contains(&idx)
                    || actual.as_deref() != Some(want.as_str())
                {
                    return false;
                }
            }
            true
        };
        let committed_boundary = trusted_committed_boundary(
            &self.state.conversation,
            &checkpoint.record.history_boundary,
            "reconcile_unsettled_primary_commits",
        );
        let window_has_discovery = |start: usize, len: usize, conv: &[ConversationItem]| -> bool {
            start
                .checked_add(len)
                .and_then(|end| conv.get(start..end))
                .is_some_and(|slice| {
                    slice
                        .iter()
                        .any(|item| matches!(item, ConversationItem::Discovery { .. }))
                })
        };
        // Per-entry matched slice [start, end), in reconcile_entries order.
        let mut entry_slices: Vec<Option<(usize, usize)>> = Vec::with_capacity(reconcile_entries.len());
        for entry in &reconcile_entries {
            if entry.ordinary_digests.is_empty() {
                entry_slices.push(None);
                continue;
            }
            // apex fallback bound: the rejected attempt's slice ends no later than its tracked
            // history_end; anything appended since (the live turn) is out of reach for both the
            // preferred match and the latest-match fallback. history_end follows live removals
            // (formal item 6, harness-lab 3d9031f), which an append_seq count could not.
            let end_limit = usize::try_from(entry.history_end)
                .unwrap_or(usize::MAX)
                .min(item_digests.len());
            let within_limit = |start: usize| {
                start
                    .checked_add(entry.ordinary_digests.len())
                    .is_some_and(|end| end <= end_limit)
            };
            // formal Q3 (harness-lab 5093801): the window gate uses the lower of the trusted
            // boundary and the entry's own committed floor, so a settled rewrite whose checkpoint
            // now covers this pending slice does not hide it. The partner check below keeps the
            // global boundary, so committed partners stay protected.
            let gate_boundary = committed_boundary
                .min(usize::try_from(entry.committed_floor).unwrap_or(usize::MAX));
            let preferred = usize::try_from(entry.history_start).ok();
            let matched_start = if let Some(start) = preferred
                && within_limit(start)
                && (start >= gate_boundary
                    || window_has_discovery(
                        start,
                        entry.ordinary_digests.len(),
                        &self.state.conversation,
                    ))
                && matches_slice(
                    start,
                    &entry.ordinary_digests,
                    &protected,
                    &remove_indices,
                    &item_digests,
                ) {
                Some(start)
            } else if let Some(max_start) = end_limit.checked_sub(entry.ordinary_digests.len()) {
                (0..=max_start).rev().find(|&start| {
                    (start >= gate_boundary
                        || window_has_discovery(
                            start,
                            entry.ordinary_digests.len(),
                            &self.state.conversation,
                        ))
                        && matches_slice(
                            start,
                            &entry.ordinary_digests,
                            &protected,
                            &remove_indices,
                            &item_digests,
                        )
                })
            } else {
                None
            };
            if let Some(start) = matched_start {
                for offset in 0..entry.ordinary_digests.len() {
                    remove_indices.insert(start + offset);
                }
                entry_slices.push(Some((start, start + entry.ordinary_digests.len())));
            } else {
                entry_slices.push(None);
            }
        }
        // Pair-complete rollback by call_id (formal RMOUT, apex r3 "remove-both"): a Discovery
        // Call or Output inside a rolled-back slice takes every Discovery item with the same
        // call_id outside the slice with it, in both directions, so the rollback never leaves an
        // orphan Output (NoOrphanOut) or an unanswered Call. If any such partner is protected
        // (view-linked or ledgered) or below the committed boundary, the whole entry is skipped:
        // nothing is removed for it and it leaves the unsettled set (DropEntry, formal addendum 2,
        // harness-lab 758dbc9).
        let mut entry_blocked = vec![false; reconcile_entries.len()];
        let mut partner_indices: BTreeSet<usize> = BTreeSet::new();
        for (entry_idx, slice) in entry_slices.iter().enumerate() {
            let Some((start, end)) = *slice else {
                continue;
            };
            match discovery_partners_outside(
                &self.state.conversation,
                start..end,
                &protected,
                committed_boundary,
            ) {
                Ok(partners) => partner_indices.extend(partners),
                Err(()) => {
                    entry_blocked[entry_idx] = true;
                    for idx in start..end {
                        remove_indices.remove(&idx);
                    }
                }
            }
        }
        // formal item 6: an entry whose slice matched nothing leaves the unsettled set below.
        // That is expected when its slice is already gone (an earlier adoption removed it, and
        // its call ids still clear orphan synthetic results), so it is logged and counted, not
        // asserted.
        for (entry, slice) in reconcile_entries.iter().zip(&entry_slices) {
            if !entry.ordinary_digests.is_empty() && slice.is_none() {
                note_unmatched_unsettled_drop("reconcile_unsettled_primary_commits", entry);
            }
        }
        remove_indices.extend(partner_indices);
        let mut settleable_entries = Vec::with_capacity(reconcile_entries.len());
        for (entry, blocked) in reconcile_entries.into_iter().zip(entry_blocked) {
            if !blocked {
                settleable_entries.push(entry);
                continue;
            }
            // A skipped entry never makes this function return false (formal xcheck point 8: a
            // false return turns every later Rejected settle into R3 until compaction).
            // DropEntry: the entry is not re-queued, so it leaves the set.
            note_partner_skip("reconcile_unsettled_primary_commits", &entry.request);
        }
        let reconcile_entries = settleable_entries;
        // Also remove any orphaned synthetic `ToolResult` items for `tool_call_id`s belonging to
        // rolled-back uncommitted `Assistant` items (including when a prior C3 adoption already
        // removed the `Assistant` item after a transient outage had synthesized its `ToolResult`).
        let mut removed_tool_call_ids: BTreeSet<String> = BTreeSet::new();
        for entry in &reconcile_entries {
            for id in &entry.tool_call_ids {
                removed_tool_call_ids.insert(id.clone());
            }
        }
        for &idx in &remove_indices {
            if let Some(ConversationItem::Assistant(assistant)) = self.state.conversation.get(idx) {
                for call in &assistant.tool_calls {
                    removed_tool_call_ids.insert(call.id.as_ref().to_owned());
                }
            }
        }
        if !removed_tool_call_ids.is_empty() {
            let mut kept_tool_call_ids: BTreeSet<&str> = BTreeSet::new();
            for (idx, item) in self.state.conversation.iter().enumerate() {
                if !remove_indices.contains(&idx)
                    && let ConversationItem::Assistant(assistant) = item
                {
                    for call in &assistant.tool_calls {
                        kept_tool_call_ids.insert(call.id.as_ref());
                    }
                }
            }
            for (idx, item) in self.state.conversation.iter().enumerate() {
                if !protected.contains(&idx)
                    && let ConversationItem::ToolResult(result) = item
                    && removed_tool_call_ids.contains(result.tool_call_id.as_str())
                    && !kept_tool_call_ids.contains(result.tool_call_id.as_str())
                {
                    remove_indices.insert(idx);
                }
            }
        }
        // Only Selected turns arm entries and a Selected turn never emits a client-executed
        // (M2) Discovery item, so none can be in the removal set. Assert it, do not filter it:
        // a silent skip would itself split a pair.
        let client_discovery_in_removal = remove_indices.iter().any(|&idx| {
            matches!(
                self.state.conversation.get(idx),
                Some(ConversationItem::Discovery { item }) if item.is_client_executed()
            )
        });
        debug_assert!(
            !client_discovery_in_removal,
            "unsettled primary rollback must never remove a client-executed Discovery item"
        );
        if client_discovery_in_removal {
            tracing::error!(
                "Unsettled primary rollback removal set holds a client-executed Discovery item"
            );
        }
        if remove_indices.is_empty() {
            self.state.native.unsettled_primary_commits = keep_pending;
            return true;
        }
        let settles = self.rewrites_settle();
        let (removed, _) = self.rewrite_history(HistoryRewrite::IntegrityRepair, |conversation| {
            let before_len = conversation.len();
            let mut idx = 0usize;
            conversation.retain(|_| {
                let keep = !remove_indices.contains(&idx);
                idx += 1;
                keep
            });
            before_len.saturating_sub(conversation.len())
        });
        let settled = if settles {
            if self.state.native.pending_rewrite.is_some() {
                self.settle_native_rewrite().await
            } else {
                false
            }
        } else {
            removed > 0
        };
        if settled {
            tracing::info!(
                removed_items = remove_indices.len(),
                "Reconciled uncommitted primary response items after non-landing commit"
            );
            // formal item 6 / F3: the entries left pending keep their slice start and end across
            // this rollback (it removed exactly remove_indices from the pre-rollback history).
            for entry in &mut keep_pending {
                for index in [
                    &mut entry.history_start,
                    &mut entry.history_end,
                    &mut entry.committed_floor,
                ] {
                    let bound = usize::try_from(*index).unwrap_or(usize::MAX);
                    let below = remove_indices.range(..bound).count();
                    *index = index.saturating_sub(u64::try_from(below).unwrap_or(u64::MAX));
                }
            }
            self.state.native.unsettled_primary_commits = keep_pending;
            true
        } else {
            keep_pending.extend(reconcile_entries);
            self.state.native.unsettled_primary_commits = keep_pending;
            false
        }
    }

    /// Boot / reload recovery for uncommitted response slices whose primary is `Rejected` on disk
    /// (covering both crash window (a) immediately after `apply_native_orphan_primary_rejects`
    /// transitions `Pending -> Rejected` and crash window (b) where C4 already landed `Rejected`
    /// before the rollback rewrite).
    ///
    /// Reconstructs each candidate window purely from on-disk checkpoint state:
    /// - `history_start` from `source.ordered_blocks[block_start].coordinates.item` (with
    ///   fallback to `record.history_boundary.items` when the response has zero blocks);
    /// - `ordinary_items` and whole-slice `ordinary_digest` from `NativePrimaryRecord`.
    ///
    /// Safety guards:
    /// - Skips any primary owned by an active/unfinished in-process lease in
    ///   `self.state.native.leases` (`!is_finished()`, live `primary_pending`, or an in-process
    ///   Inactive turn's staged `unsettled_primary_commit` before `PushToolResult` arrives), while
    ///   allowing recovery of finished leases retained only for `capture_failure` reporting.
    /// - Never touches committed primaries (`primary_resolution == "Committed"` or any occurrence
    ///   with a `view_item.is_some()` link) or any `protected` index (`active.view_links` / `ledger.accounting`).
    /// - Requires an exact cryptographic `ordinary_slice_digest` match AND at least one unlinked
    ///   `ConversationItem::Discovery` item in the window (protecting plain-text Inactive responses).
    /// - For a matched window containing an `Assistant` `tool_call` answered by a real (non-synthetic)
    ///   `ConversationItem::ToolResult` (`repair.is_none()` and not synthesized by `ChatState::new`),
    ///   preserves the `Assistant` item (all blocks untouched) and its `ToolResult`, stripping ONLY
    ///   the unlinked `ConversationItem::Discovery` items inside that matched window so subsequent
    ///   `Selected` planning never hits `InvalidHistory`.
    /// - For an unanswered matched window, removes the whole uncommitted slice plus any orphan
    ///   synthetic `ToolResult` items (`repair.is_some()` or load-synthesized) belonging to removed
    ///   `Assistant` call ids and prunes those ids from `load_repaired`.
    /// - Idempotent: once `Discovery` items are stripped (or the slice is removed), the window no
    ///   longer matches `ordinary_slice_digest` or contains `Discovery`, so recovery is a 0-write no-op.
    pub(super) async fn reconcile_rejected_primary_slices_from_disk(&mut self, selected: bool) {
        use crate::persistence::native::{history_boundary, ordinary_slice_digest};
        use std::collections::BTreeSet;
        if !(selected || self.native_cancel_writes_in_inactive())
            || self.state.native.unavailable.is_some()
            || self.state.native.reload_after_reject
        {
            return;
        }
        let Some(checkpoint) = self.state.native.checkpoint.clone() else {
            return;
        };
        let Ok(candidates) = checkpoint.rejected_primary_slice_candidates() else {
            return;
        };
        if candidates.is_empty() {
            self.state.native.deferred_dangling_rejected_slice = false;
            return;
        }
        let lease_is_active = |owner: &crate::persistence::native::NativeActorLease| {
            !owner.capability.is_finished()
                || owner.primary_pending.is_some()
                || (!selected
                    && (owner.unsettled_primary_commit.is_some()
                        || owner.passive_commit_attempted))
        };
        let candidates: Vec<_> = candidates
            .into_iter()
            .filter(|cand| {
                !self.state.native.leases.values().any(|owner| {
                    owner.capability.request() == cand.request.as_str()
                        && owner.capability.ordinal() == cand.lease
                        && lease_is_active(owner)
                })
            })
            .collect();
        if candidates.is_empty() {
            if selected {
                self.state.native.deferred_dangling_rejected_slice = false;
            }
            return;
        }
        // Settle any pre-existing pending rewrite BEFORE computing protected/item indices so an
        // earlier shift (e.g. a prepended System item) cannot misalign `remove_indices`.
        let (checkpoint, candidates) = if self.state.native.pending_rewrite.is_some() {
            if !self.settle_native_rewrite().await {
                if self.state.native.unavailable.is_none() {
                    self.state.native.reload_after_reject = true;
                }
                return;
            }
            if self.state.native.unavailable.is_some() || self.state.native.reload_after_reject {
                return;
            }
            let Some(checkpoint) = self.state.native.checkpoint.clone() else {
                return;
            };
            let Ok(candidates) = checkpoint.rejected_primary_slice_candidates() else {
                return;
            };
            let candidates: Vec<_> = candidates
                .into_iter()
                .filter(|cand| {
                    !self.state.native.leases.values().any(|owner| {
                        owner.capability.request() == cand.request.as_str()
                            && owner.capability.ordinal() == cand.lease
                            && lease_is_active(owner)
                    })
                })
                .collect();
            if candidates.is_empty() {
                if selected {
                    self.state.native.deferred_dangling_rejected_slice = false;
                }
                return;
            }
            (checkpoint, candidates)
        } else {
            (checkpoint, candidates)
        };
        let mut protected = BTreeSet::new();
        for link in checkpoint
            .active
            .view_links
            .iter()
            .chain(checkpoint.ledger.accounting.iter())
        {
            if let Some(index) = link.view_item
                && let Ok(index) = usize::try_from(index)
            {
                protected.insert(index);
            }
        }
        let window_answered_by_real_tool_result = |start: usize, end: usize| -> bool {
            let Some(slice) = self.state.conversation.get(start..end) else {
                return false;
            };
            let after = self.state.conversation.get(end..).unwrap_or_default();
            slice.iter().any(|item| {
                let ConversationItem::Assistant(assistant) = item else {
                    return false;
                };
                assistant.tool_calls.iter().any(|call| {
                    let call_id = call.id.as_ref();
                    for later in after {
                        match later {
                            ConversationItem::Assistant(later_assistant)
                                if later_assistant
                                    .tool_calls
                                    .iter()
                                    .any(|later_call| later_call.id.as_ref() == call_id) =>
                            {
                                // A later Assistant re-emitted this call id; any ToolResult
                                // after that answers the later Assistant, not this slice.
                                break;
                            }
                            ConversationItem::ToolResult(result)
                                if result.tool_call_id == call_id =>
                            {
                                if result.repair.is_none()
                                    && !self
                                        .state
                                        .native
                                        .load_synthesized_tool_call_ids
                                        .contains(&result.tool_call_id)
                                {
                                    return true;
                                }
                            }
                            _ => {}
                        }
                    }
                    false
                })
            })
        };
        let window_has_dangling_tool_call = |start: usize, end: usize| -> bool {
            let Some(slice) = self.state.conversation.get(start..end) else {
                return false;
            };
            let after = self.state.conversation.get(end..).unwrap_or_default();
            slice.iter().any(|item| {
                let ConversationItem::Assistant(assistant) = item else {
                    return false;
                };
                assistant.tool_calls.iter().any(|call| {
                    let call_id = call.id.as_ref();
                    let mut answered = false;
                    for later in after {
                        match later {
                            ConversationItem::Assistant(later_assistant)
                                if later_assistant
                                    .tool_calls
                                    .iter()
                                    .any(|later_call| later_call.id.as_ref() == call_id) =>
                            {
                                break;
                            }
                            ConversationItem::ToolResult(result)
                                if result.tool_call_id == call_id =>
                            {
                                answered = true;
                                break;
                            }
                            _ => {}
                        }
                    }
                    !answered
                })
            })
        };
        let item_digests: Vec<Option<String>> = self
            .state
            .conversation
            .iter()
            .map(|item| {
                history_boundary(std::slice::from_ref(item))
                    .ok()
                    .map(|boundary| boundary.digest)
            })
            .collect();
        let mut claimed_indices = BTreeSet::new();
        let mut remove_indices = BTreeSet::new();
        let disk_committed_boundary = trusted_committed_boundary(
            &self.state.conversation,
            &checkpoint.record.history_boundary,
            "reconcile_rejected_primary_slices_from_disk",
        );
        let mut rolled_back_leases: Vec<(String, u64)> = Vec::new();
        let mut deferred_dangling = false;
        let matches_window = |start: usize,
                              len: usize,
                              expected_digest: &str,
                              protected: &BTreeSet<usize>,
                              claimed: &BTreeSet<usize>,
                              digests: &[Option<String>],
                              conv: &[ConversationItem]|
         -> bool {
            let Some(end) = start.checked_add(len) else {
                return false;
            };
            let Some(slice) = conv.get(start..end) else {
                return false;
            };
            if !slice
                .iter()
                .any(|item| matches!(item, ConversationItem::Discovery { .. }))
            {
                return false;
            }
            let Some(window_digests) = digests.get(start..end) else {
                return false;
            };
            let mut collected = Vec::with_capacity(len);
            for (offset, actual) in window_digests.iter().enumerate() {
                let idx = start + offset;
                if protected.contains(&idx) || claimed.contains(&idx) {
                    return false;
                }
                let Some(digest) = actual else {
                    return false;
                };
                collected.push(digest.clone());
            }
            ordinary_slice_digest(&collected).ok().as_deref() == Some(expected_digest)
        };
        for cand in &candidates {
            let Ok(len) = usize::try_from(cand.ordinary_items) else {
                continue;
            };
            if len == 0 {
                continue;
            }
            let preferred = usize::try_from(cand.history_start).ok();
            let matched_start = if let Some(start) = preferred
                && matches_window(
                    start,
                    len,
                    &cand.ordinary_digest,
                    &protected,
                    &claimed_indices,
                    &item_digests,
                    &self.state.conversation,
                ) {
                Some(start)
            } else if let Some(max_start) = item_digests.len().checked_sub(len) {
                (0..=max_start).rev().find(|&start| {
                    matches_window(
                        start,
                        len,
                        &cand.ordinary_digest,
                        &protected,
                        &claimed_indices,
                        &item_digests,
                        &self.state.conversation,
                    )
                })
            } else {
                None
            };
            if let Some(start) = matched_start {
                let answered_by_real_tool_result =
                    window_answered_by_real_tool_result(start, start + len);
                // Formal assumption 1 guard (`NoDanglingKept`): never strip only Discovery from a
                // partly answered window while a sibling tool_call in that window still has no
                // ToolResult (real or synthetic) at all; defer until the sibling completes or is
                // repaired.
                if answered_by_real_tool_result
                    && window_has_dangling_tool_call(start, start + len)
                {
                    deferred_dangling = true;
                    for offset in 0..len {
                        claimed_indices.insert(start + offset);
                    }
                    continue;
                }
                // Same remove-both-by-call_id partner cleanup as the unsettled rollback (formal
                // xcheck point 3, fleet 2c602b201): a server partner outside the window leaves
                // with it, a server Output whose Call is committed leaves alone (the Call stays
                // live-pending), and any other committed partner skips the candidate (DropEntry).
                // Every Discovery item in the window is removed on both arms below.
                let partners = match discovery_partners_outside(
                    &self.state.conversation,
                    start..start + len,
                    &protected,
                    disk_committed_boundary,
                ) {
                    Ok(partners) => partners,
                    Err(()) => {
                        // Skip the rollback for this candidate (DropEntry); disk candidates are
                        // re-derived on every boot or reload.
                        note_partner_skip("reconcile_rejected_primary_slices_from_disk", &cand.request);
                        for offset in 0..len {
                            claimed_indices.insert(start + offset);
                        }
                        continue;
                    }
                };
                debug_assert!(
                    !partners.iter().chain(&(start..start + len).collect::<Vec<_>>()).any(|&idx| {
                        matches!(
                            self.state.conversation.get(idx),
                            Some(ConversationItem::Discovery { item }) if item.is_client_executed()
                        )
                    }),
                    "rejected-slice rollback reached a client-executed Discovery"
                );
                rolled_back_leases.push((cand.request.clone(), cand.lease));
                for offset in 0..len {
                    let idx = start + offset;
                    claimed_indices.insert(idx);
                    if !answered_by_real_tool_result
                        || matches!(
                            self.state.conversation.get(idx),
                            Some(ConversationItem::Discovery { .. })
                        )
                    {
                        remove_indices.insert(idx);
                    }
                }
                claimed_indices.extend(partners.iter().copied());
                remove_indices.extend(partners);
            }
        }
        if remove_indices.is_empty() {
            if selected || deferred_dangling {
                self.state.native.deferred_dangling_rejected_slice = deferred_dangling;
            }
            return;
        }
        let mut removed_tool_call_ids: BTreeSet<String> = BTreeSet::new();
        for &idx in &remove_indices {
            if let Some(ConversationItem::Assistant(assistant)) = self.state.conversation.get(idx) {
                for call in &assistant.tool_calls {
                    removed_tool_call_ids.insert(call.id.as_ref().to_owned());
                }
            }
        }
        if !removed_tool_call_ids.is_empty() {
            let orphan_result_indices: Vec<usize> = self
                .state
                .conversation
                .iter()
                .enumerate()
                .filter_map(|(idx, item)| {
                    if protected.contains(&idx) || remove_indices.contains(&idx) {
                        return None;
                    }
                    let ConversationItem::ToolResult(result) = item else {
                        return None;
                    };
                    if !removed_tool_call_ids.contains(result.tool_call_id.as_str()) {
                        return None;
                    }
                    let is_synthetic = result.repair.is_some()
                        || self
                            .state
                            .native
                            .load_synthesized_tool_call_ids
                            .contains(&result.tool_call_id);
                    if !is_synthetic {
                        return None;
                    }
                    // Attribute this synthetic ToolResult to the most recent preceding Assistant
                    // that declared `result.tool_call_id`. Only remove it when that owning
                    // Assistant is being removed (never when a preserved/answered Assistant owns
                    // it, and never blocked by an unrelated earlier kept Assistant reusing the id).
                    let owner_assistant = self.state.conversation.get(..idx).and_then(|before| {
                        before.iter().rposition(|prev| {
                            matches!(
                                prev,
                                ConversationItem::Assistant(assistant)
                                    if assistant
                                        .tool_calls
                                        .iter()
                                        .any(|call| call.id.as_ref() == result.tool_call_id.as_str())
                            )
                        })
                    });
                    owner_assistant
                        .is_some_and(|a_idx| remove_indices.contains(&a_idx))
                        .then_some(idx)
                })
                .collect();
            for idx in orphan_result_indices {
                remove_indices.insert(idx);
            }
        }
        let settles = self.rewrites_settle();
        let (removed, _) = self.rewrite_history(HistoryRewrite::IntegrityRepair, |conversation| {
            let before_len = conversation.len();
            let mut idx = 0usize;
            conversation.retain(|_| {
                let keep = !remove_indices.contains(&idx);
                idx += 1;
                keep
            });
            before_len.saturating_sub(conversation.len())
        });
        let settled = if settles {
            if self.state.native.pending_rewrite.is_some() {
                self.settle_native_rewrite().await
            } else {
                false
            }
        } else {
            removed > 0
        };
        if settled {
            if selected || deferred_dangling {
                self.state.native.deferred_dangling_rejected_slice = deferred_dangling;
            }
            self.state.native.rejected_primary_slice_reconciled = true;
            for (req, lease_ordinal) in &rolled_back_leases {
                if let Some(owner) = self.state.native.leases.get_mut(lease_ordinal)
                    && owner.capability.request() == req.as_str()
                {
                    owner.unsettled_primary_commit = None;
                    owner.passive_commit_attempted = false;
                }
            }
            if !removed_tool_call_ids.is_empty() {
                let remaining_synthetic_ids: BTreeSet<&str> = self
                    .state
                    .conversation
                    .iter()
                    .filter_map(|item| match item {
                        ConversationItem::ToolResult(result)
                            if result.repair.is_some()
                                || self
                                    .state
                                    .native
                                    .load_synthesized_tool_call_ids
                                    .contains(&result.tool_call_id) =>
                        {
                            Some(result.tool_call_id.as_str())
                        }
                        _ => None,
                    })
                    .collect();
                self.state.native.load_repaired.retain(|id| {
                    !removed_tool_call_ids.contains(id)
                        || remaining_synthetic_ids.contains(id.as_str())
                });
                self.state
                    .native
                    .load_synthesized_tool_call_ids
                    .retain(|id| {
                        !removed_tool_call_ids.contains(id)
                            || remaining_synthetic_ids.contains(id.as_str())
                    });
            }
            tracing::info!(
                removed_items = remove_indices.len(),
                "Reconciled uncommitted rejected primary response items from disk"
            );
        } else if self.state.native.unavailable.is_none() {
            // The rewrite did not commit; reload on the next command so recovery can retry cleanly.
            self.state.native.reload_after_reject = true;
        }
    }

    pub(super) async fn settle_native_primary_commit(
        &mut self,
        lease: &xai_grok_sampling_types::conversation::native_search_history::NativeCaptureLease,
        expects_primary: bool,
    ) -> Result<
        crate::persistence::native::NativePrimaryCommitSettlement,
        xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
    > {
        use crate::persistence::native::{NativePrimaryCommitSettlement, NativePrimaryDecision};
        use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
        // Promote any staged unsettled commit from this Selected lease into the deferred
        // reconciliation queue BEFORE checking `unavailable`/`reload_after_reject` so that a
        // transient reload timeout still reconciles once disk recovers.
        if let Some(owner) = self
            .state
            .native
            .leases
            .get_mut(&lease.ordinal())
            .filter(|owner| owner.capability.same_lease(lease))
        {
            owner.passive_commit_attempted = false;
            if let Some(staged) = owner.unsettled_primary_commit.take() {
                self.arm_unsettled_primary_commit(staged);
            }
        }
        if let Some(reason) = self.state.native.unavailable {
            return Err(reason);
        }
        if self.state.native.reload_after_reject {
            return Err(NativeUnavailable::Indeterminate);
        }
        // If `resolve_native_primary(Committed)` failed before attempting persistence (or was
        // skipped on a phase mismatch), the lease may still hold a live `primary_pending`.
        // Record its pushed slice and reject the Pending primary cleanly on disk so it is not
        // stranded, then reconcile the uncommitted items out of conversation history.
        let still_pending = self
            .state
            .native
            .leases
            .get(&lease.ordinal())
            .filter(|owner| owner.capability.same_lease(lease))
            .and_then(|owner| owner.primary_pending.clone());
        if let Some(pending) = still_pending {
            let entry =
                self.build_unsettled_primary_commit(lease.request(), lease.ordinal(), &pending);
            self.arm_unsettled_primary_commit(entry);
            if let Err(reason) = self
                .resolve_native_primary(lease.clone(), NativePrimaryDecision::Rejected)
                .await
            {
                return Err(self.state.native.unavailable.unwrap_or(reason));
            }
        }
        if let Some(reason) = self.state.native.unavailable {
            return Err(reason);
        }
        if self.state.native.reload_after_reject {
            return Err(NativeUnavailable::Indeterminate);
        }
        let resolution = self
            .state
            .native
            .checkpoint
            .as_ref()
            .map(|checkpoint| {
                checkpoint.primary_resolution_for(lease.request(), lease.ordinal(), None)
            })
            .transpose()?
            .flatten();
        match resolution.as_deref() {
            Some("Committed") => {
                self.state.native.unsettled_primary_commits.retain(|entry| {
                    !(entry.request == lease.request() && entry.lease == lease.ordinal())
                });
                if let Some(owner) = self.state.native.leases.get_mut(&lease.ordinal())
                    && owner.capability.same_lease(lease)
                {
                    owner.primary_decision = Some(NativePrimaryDecision::Committed);
                }
                Ok(NativePrimaryCommitSettlement::Committed)
            }
            Some("Rejected") => {
                if !self.reconcile_unsettled_primary_commits().await {
                    return Err(self
                        .state
                        .native
                        .unavailable
                        .unwrap_or(NativeUnavailable::Indeterminate));
                }
                Ok(NativePrimaryCommitSettlement::NotCommitted)
            }
            Some("Pending") => Err(self
                .state
                .native
                .unavailable
                .unwrap_or(NativeUnavailable::Indeterminate)),
            Some(_) => Err(NativeUnavailable::InvalidReference),
            None => {
                let has_unsettled = self
                    .state
                    .native
                    .unsettled_primary_commits
                    .iter()
                    .any(|entry| entry.request == lease.request() && entry.lease == lease.ordinal());
                let owner_failed = self
                    .state
                    .native
                    .leases
                    .get(&lease.ordinal())
                    .filter(|owner| owner.capability.same_lease(lease))
                    .is_some_and(|owner| {
                        owner.capture_failure.is_some() || owner.primary_pending.is_some()
                    });
                if !expects_primary && !has_unsettled && !owner_failed {
                    Ok(NativePrimaryCommitSettlement::NoPrimary)
                } else {
                    if !self.reconcile_unsettled_primary_commits().await {
                        return Err(self
                            .state
                            .native
                            .unavailable
                            .unwrap_or(NativeUnavailable::Indeterminate));
                    }
                    Ok(NativePrimaryCommitSettlement::NotCommitted)
                }
            }
        }
    }

    /// Repair dangling tool calls (assistant call IDs with no `ToolResult`) and persist.
    /// Idempotent. Only call at write boundaries where the previous turn is over.
    /// Do not call from read handlers — concurrent tool execution would look dangling.
    pub(super) fn ensure_conversation_integrity(&mut self) {
        self.ensure_conversation_integrity_with_reason(DanglingToolCallReason::UserCancelled);
    }

    /// Like [`Self::ensure_conversation_integrity`] but takes an explicit reason.
    pub(super) fn ensure_conversation_integrity_with_reason(
        &mut self,
        reason: DanglingToolCallReason,
    ) {
        self.ensure_conversation_integrity_answering(reason, HashMap::new());
    }

    fn ensure_conversation_integrity_answering(
        &mut self,
        reason: DanglingToolCallReason,
        mut answers: HashMap<String, String>,
    ) {
        // kp-port-b (add30 A(b), formal condition 1): the checkpoint transition is
        // queued before the repaired history, on the same ordered persistence channel.
        let dangling = xai_grok_sampling_types::dangling_tool_call_ids(&self.state.conversation);
        let selected = self.state.native.last_bound_requirement
            == Some(xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::Selected);
        // add31 stamp scope (i): the same gate as `write_native_cancel`.
        let stamp = (selected || self.native_cancel_writes_in_inactive())
            .then(|| xai_grok_sampling_types::ToolResultRepair::from(reason));
        if !dangling.is_empty() {
            let resolution = match reason {
                DanglingToolCallReason::UserCancelled => {
                    crate::persistence::native::NativeCancelResolution::UserCancelled
                }
                DanglingToolCallReason::HarnessHalted { .. } => {
                    crate::persistence::native::NativeCancelResolution::HarnessHalted
                }
            };
            self.write_native_cancel(&dangling, resolution, selected);
        }
        self.rewrite_history(HistoryRewrite::IntegrityRepair, |conversation| {
            let deduped = dedup_duplicate_tool_results(conversation);
            if deduped > 0 {
                tracing::info!(
                    deduped_count = deduped,
                    "Removed duplicate tool results in conversation"
                );
            }
            // add31: stamp only the synthesized fallback, never a supplied answer.
            let repaired = repair_dangling_tool_calls_stamped(conversation, |id, name| {
                match answers.remove(id) {
                    Some(answer) => (answer, None),
                    None => (synthetic_dangling_result_text(name, reason), stamp),
                }
            });
            if repaired > 0 || deduped > 0 {
                tracing::info!(
                    repaired_count = repaired,
                    "Repaired dangling tool calls in conversation"
                );
            }
            repaired + deduped
        });
        if !answers.is_empty() {
            tracing::debug!(
                leftover = answers.len(),
                "answers for tool calls that already had a result were not written"
            );
        }
    }

    /// The single øp switch (`NATIVE_CANCEL_TRANSITION_WRITES_IN_INACTIVE`), with a
    /// unit-test override so both settings are exercised.
    fn native_cancel_writes_in_inactive(&self) -> bool {
        #[cfg(test)]
        if let Some(value) = self.state.native.cancel_writes_in_inactive_override {
            return value;
        }
        crate::persistence::native::NATIVE_CANCEL_TRANSITION_WRITES_IN_INACTIVE
    }

    /// Queue the kp-port-b cancel transition for `repaired` ids. Never fails the
    /// caller: a refusal or a failed write sets `native.unavailable` (as the
    /// append path does). `selected` is true for a Selected bound build or owner.
    pub(super) fn write_native_cancel(
        &mut self,
        repaired: &[String],
        resolution: crate::persistence::native::NativeCancelResolution,
        selected: bool,
    ) -> NativeCancelQueued {
        use crate::persistence::native::{NativeCancelAck, NativeWrite, digest};
        if !(selected || self.native_cancel_writes_in_inactive())
            || self.state.native.unavailable.is_some()
            || self.state.native.reload_after_reject
        {
            // q2: held while memory may lag the disk (reload_after_reject).
            return NativeCancelQueued::Held;
        }
        let Some(previous) = self.state.native.checkpoint.clone() else {
            return NativeCancelQueued::Held;
        };
        let candidate =
            match previous.cancel_clients(repaired, resolution, &self.state.conversation) {
                Ok(Some(candidate)) => std::sync::Arc::new(candidate),
                Ok(None) => return NativeCancelQueued::NoTarget,
                Err(reason) => {
                    self.record_native_refusal("cancel_write", "cancel_refused", Some(reason));
                    self.fail_native_known_bad(reason, false);
                    return NativeCancelQueued::Held;
                }
            };
        let delivery = |checkpoint: &crate::persistence::native::NativeCheckpoint, id: &str| {
            checkpoint
                .ledger
                .lifecycle
                .waiting_clients
                .iter()
                .find(|waiting| waiting.client_id == id)
                .map(|waiting| waiting.delivery.clone())
        };
        let cancelled: Vec<String> = repaired
            .iter()
            .filter(|id| {
                delivery(&previous, id).as_deref() == Some("Waiting")
                    && delivery(&candidate, id).as_deref() == Some("Unavailable")
            })
            .cloned()
            .collect();
        let transaction = format!(
            "cancel:{}:{}",
            resolution.as_str(),
            candidate.record.generation
        );
        let write = NativeWrite {
            previous_generation: previous.record.generation,
            transaction: transaction.clone(),
            checkpoint: candidate.clone(),
        };
        let receiver = if previous.compound_lineage {
            self.persistence.persist_native_checkpoint_and_ack(
                write,
                crate::persistence::native::NativePendingProtection::default(),
            )
        } else {
            self.persistence.persist_native_generation_and_ack(write)
        };
        self.state.native.cancel_ack.push(NativeCancelAck {
            receiver,
            generation: candidate.record.generation,
            digest: digest(&candidate.bytes),
            legacy_transaction: (!previous.compound_lineage).then_some(transaction),
        });
        self.state.native.checkpoint = Some(candidate);
        NativeCancelQueued::Queued(cancelled)
    }

    /// n17 boot pass (apex HANDOFF-apex-n17-pending.md@bce1e73, øp 2026-12-13): resolve each
    /// Pending primary of the bootstrap snapshot `Rejected`, one acknowledged write per orphan,
    /// under the same switch as the cancel transition (held for the Selected registration when
    /// it is off). Skipped while native is unavailable. A refused, failed or late write leaves
    /// the leak and never sets `native.unavailable` (failure policy 4); the rest stay Pending
    /// for the next bootstrap.
    pub(super) async fn apply_native_orphan_primary_rejects(&mut self, selected: bool) {
        use crate::persistence::native::{NativeAppendAck, NativeWrite, digest};
        if self.state.native.orphan_primaries.is_empty()
            || !(selected || self.native_cancel_writes_in_inactive())
            || self.state.native.unavailable.is_some()
            || self.state.native.reload_after_reject
        {
            return;
        }
        let mut keys = std::mem::take(&mut self.state.native.orphan_primaries).into_iter();
        while let Some(key) = keys.next() {
            let Some(previous) = self.state.native.checkpoint.clone() else {
                return;
            };
            let candidate = match previous.reject_orphan_primary(&key, &self.state.conversation) {
                Ok(Some(candidate)) => std::sync::Arc::new(candidate),
                Ok(None) => continue,
                Err(reason) => {
                    tracing::warn!(site = "orphan_primary_reject", request = %key.0, ?reason, "native orphan primary reject refused; leaving it Pending");
                    self.record_native_refusal(
                        "orphan_primary_reject",
                        "candidate_refused",
                        Some(reason),
                    );
                    continue;
                }
            };
            let transaction = format!("primary-reject:{}:{}:{}", key.0, key.1, key.2);
            let write = NativeWrite {
                previous_generation: previous.record.generation,
                transaction: transaction.clone(),
                checkpoint: candidate.clone(),
            };
            let receiver = if previous.compound_lineage {
                self.persistence.persist_native_checkpoint_and_ack(
                    write,
                    crate::persistence::native::NativePendingProtection::default(),
                )
            } else {
                self.persistence.persist_native_generation_and_ack(write)
            };
            let limit = self.native_timeouts().cancel_settle;
            let started = tokio::time::Instant::now();
            let expected = (candidate.record.generation, digest(&candidate.bytes));
            match tokio::time::timeout(limit, receiver).await {
                Ok(Ok(Ok(NativeAppendAck::Applied { generation, digest })))
                    if (generation, digest.clone()) == expected =>
                {
                    let installed = if previous.compound_lineage {
                        candidate
                    } else {
                        Self::anchor_on_legacy_head(candidate, &transaction)
                    };
                    self.install_native_checkpoint(Some(installed));
                }
                outcome => {
                    // Treat timeout, dropped reply, mismatched ack, AND `Err(Indeterminate)`
                    // (lock-busy / post-publish unknown outcome) as unknown outcomes so `key` is
                    // re-queued for the reload pass; give up on explicit non-clearable storage
                    // errors like `Persistence` per n17 failure policy 4 so a read-only disk does
                    // not retry infinitely.
                    let unknown_outcome = !matches!(
                        outcome,
                        Ok(Ok(Err(reason))) if !Self::is_clearable_io_reason(reason)
                    );
                    let (branch, reason_opt, outcome) = match outcome {
                        Ok(Ok(Ok(_))) => (
                            "mismatched_ack",
                            Some(xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::Indeterminate),
                            "mismatched ack".to_string(),
                        ),
                        Ok(Ok(Err(reason))) => ("write_error", Some(reason), format!("{reason:?}")),
                        Ok(Err(_)) => (
                            "reply_dropped",
                            Some(xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::Indeterminate),
                            "dropped".to_string(),
                        ),
                        Err(_) => {
                            self.record_native_timeout("orphan_primary_reject", limit, started);
                            (
                                "timeout",
                                Some(xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::Indeterminate),
                                "timeout".to_string(),
                            )
                        }
                    };
                    tracing::warn!(site = "orphan_primary_reject", request = %key.0, outcome = %outcome, "native orphan primary reject write failed; leaving it Pending");
                    self.record_native_refusal("orphan_primary_reject", branch, reason_opt);
                    let mut remaining = Vec::new();
                    if unknown_outcome {
                        remaining.push(key);
                    }
                    remaining.extend(keys);
                    self.state.native.orphan_primaries = remaining;
                    // q2: the write may still be queued and land late, so memory is unknown
                    // until the next command re-reads the disk. Native stays available.
                    self.state.native.reload_after_reject = true;
                    return;
                }
            }
        }
    }

    /// Re-apply a cancel for the ids `ChatState::new` synthesized at load (the
    /// `rep` pass, formal r3A). Never reads ids answered in the loaded history.
    pub(super) fn apply_native_load_cancels(&mut self, selected: bool) {
        if self.state.native.load_repaired.is_empty() || self.state.native.reload_after_reject {
            return;
        }
        let repaired = self.state.native.load_repaired.clone();
        // The ids are kept only until one pass has evaluated them against an
        // available checkpoint: an Inactive bootstrap under the default switch
        // holds them for the Selected owner registration (actor/mod.rs).
        match self.write_native_cancel(
            &repaired,
            crate::persistence::native::NativeCancelResolution::UserCancelled,
            selected,
        ) {
            NativeCancelQueued::Held => {}
            NativeCancelQueued::NoTarget => self.state.native.load_repaired.clear(),
            NativeCancelQueued::Queued(cancelled) => {
                // add32 (1): stamp exactly the ids this k cancels, at queue time,
                // whatever the write does, and persist them after k (k before h,
                // as at the hook). A failed k plus any later full-history write
                // then still leaves durable `rep` ids for the next load.
                self.rewrite_history(HistoryRewrite::IntegrityRepair, |conversation| {
                    let mut stamped = 0;
                    for item in conversation.iter_mut() {
                        if let ConversationItem::ToolResult(result) = item
                            && result.repair.is_none()
                            && cancelled.contains(&result.tool_call_id)
                        {
                            result.repair =
                                Some(xai_grok_sampling_types::ToolResultRepair::UserCancelled);
                            stamped += 1;
                        }
                    }
                    stamped
                });
                self.state.native.load_repaired.clear();
            }
        }
    }

    /// Await every queued cancel-transition acknowledgement, under one shared
    /// deadline (`NativeTimeouts::cancel_settle`, 5 s; one warning when it expires); the
    /// first failed or mismatched write fails native history closed and never fails the caller.
    pub(super) async fn settle_native_cancel_ack(&mut self) {
        use crate::persistence::native::NativeAppendAck;
        use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
        let acks = std::mem::take(&mut self.state.native.cancel_ack);
        let limit = self.native_timeouts().cancel_settle;
        let started = tokio::time::Instant::now();
        let deadline = started + limit;
        let mut warned = false;
        for ack in acks {
            let received = tokio::time::timeout_at(deadline, ack.receiver).await;
            if received.is_err() && !std::mem::replace(&mut warned, true) {
                self.record_native_timeout("cancel_ack_settle", limit, started);
            }
            let failure = match received {
                Ok(Ok(Ok(NativeAppendAck::Applied { generation, digest })))
                    if generation == ack.generation && digest == ack.digest =>
                {
                    self.state.native.confirmed_generation = self
                        .state
                        .native
                        .confirmed_generation
                        .max(generation);
                    // kp-wedge (B_anchor step 1): once the ordinary cancel write is acknowledged,
                    // memory's checkpoint (still that write's) is anchored on its legacy head.
                    if let Some(transaction) = &ack.legacy_transaction
                        && let Some(checkpoint) = self.state.native.checkpoint.clone()
                        && crate::persistence::native::digest(&checkpoint.bytes) == ack.digest
                        && checkpoint.legacy_anchor.is_none()
                    {
                        self.install_native_checkpoint(Some(Self::anchor_on_legacy_head(
                            checkpoint,
                            transaction,
                        )));
                    }
                    continue;
                }
                Ok(Ok(Err(reason))) => ("write_error", reason),
                Ok(Ok(Ok(_))) => ("mismatched_ack", NativeUnavailable::Indeterminate),
                Ok(Err(_)) => ("reply_dropped", NativeUnavailable::Indeterminate),
                Err(_) => ("timeout", NativeUnavailable::Indeterminate),
            };
            self.record_native_refusal("cancel_ack_settle", failure.0, Some(failure.1));
            self.fail_native_io(failure.1, true);
        }
    }

    /// Repair dangling tool calls after a harness-initiated halt so the on-disk tail is clean.
    /// The next push repairs the same way lazily as a backstop.
    pub(super) fn repair_dangling_after_harness_halt(
        &mut self,
        class: &'static str,
        answers: HashMap<String, String>,
    ) {
        self.pop_stranded_continue_reminder();
        self.ensure_conversation_integrity_answering(
            DanglingToolCallReason::HarnessHalted { class },
            answers,
        );
    }

    /// Drop a trailing continue reminder whose continuation will never sample.
    /// Only where the turn is known dead — a live reminder must survive integrity repair.
    /// `IntegrityRepair` leaves token totals untouched, so the reminder's estimate lingers until reseed.
    pub(super) fn pop_stranded_continue_reminder(&mut self) {
        if !matches!(
            self.state.conversation.last(),
            Some(xai_grok_sampling_types::ConversationItem::User(u))
                if u.synthetic_reason
                    == xai_grok_sampling_types::SyntheticReason::LengthContinue
        ) {
            return;
        }
        self.rewrite_history(HistoryRewrite::IntegrityRepair, |conversation| {
            let mut stranded = 0;
            while matches!(
                conversation.last(),
                Some(xai_grok_sampling_types::ConversationItem::User(u))
                    if u.synthetic_reason
                        == xai_grok_sampling_types::SyntheticReason::LengthContinue
            ) {
                conversation.pop();
                stranded += 1;
            }
            tracing::info!(stranded, "Dropped stranded length-continue reminder");
            stranded
        });
    }

    /// Out-of-band history repair: run [`crate::compaction_utils::repair_history`] and persist.
    /// Unlike integrity repair, this also removes orphaned `ToolResult`s that brick sessions with 400s.
    /// `dry_run` only reports.
    pub(super) fn repair_history(
        &mut self,
        dry_run: bool,
    ) -> crate::compaction_utils::HistoryRepairReport {
        if dry_run {
            let mut copy = self.state.conversation.clone();
            return crate::compaction_utils::repair_history(&mut copy);
        }
        let mut items = self.state.conversation.clone();
        let report = crate::compaction_utils::repair_history(&mut items);
        if report.changed() {
            tracing::warn!(
                duplicates_removed = report.duplicates_removed,
                stripped_tool_result_ids = ?report.stripped_tool_result_ids,
                synthetic_results_inserted = report.synthetic_results_inserted,
                "History repair modified the conversation"
            );
            // Full replace through the guarded settle (formal's N1): memory takes it on the
            // ack, and it re-bases token estimates.
            self.replace_conversation_guarded(items);
        }
        report
    }

    /// Same URL-scoped strip as the request's, as [`HistoryRewrite::ImageStrip`].
    /// `None` when nothing matched, else occurrence count + disk ack.
    pub(super) fn strip_conversation_images(
        &mut self,
        urls: &[std::sync::Arc<str>],
    ) -> Option<(usize, StripAck)> {
        let (stripped, disk_ack) =
            self.rewrite_history(HistoryRewrite::ImageStrip, |conversation| {
                let stripped = xai_grok_sampling_types::strip_images_by_url(conversation, urls);
                if stripped > 0 {
                    tracing::warn!(
                        stripped,
                        "stripped server-rejected image(s) from stored conversation"
                    );
                }
                stripped
            });
        disk_ack.map(|ack| (stripped, ack))
    }

    /// Persisted form of the sampler's in-flight model-bound strip
    /// (XSWITCH-1, apex-ayl.58): drop every `Reasoning` + `BackendToolCall`
    /// item via the shared [`xai_grok_sampling_types::drop_model_bound_items`]
    /// definition, as [`HistoryRewrite::ModelBoundStrip`].
    /// `None` when nothing matched, else dropped count + disk ack.
    pub(super) fn strip_model_bound_history(
        &mut self,
    ) -> Option<(usize, StripAck)> {
        let (stripped, disk_ack) =
            self.rewrite_history(HistoryRewrite::ModelBoundStrip, |conversation| {
                let stripped = xai_grok_sampling_types::drop_model_bound_items(conversation);
                if stripped > 0 {
                    tracing::warn!(
                        stripped,
                        "stripped model-bound items from stored conversation"
                    );
                }
                stripped
            });
        disk_ack.map(|ack| (stripped, ack))
    }

    /// Persist the switch-time projection (XW-PROJECT-1, apex-ayl.71): re-project
    /// the live stored conversation for the new model's boundary and replace it
    /// through the single backup-gated, disk-acked flavor, as
    /// [`HistoryRewrite::SwitchProjection`]. Computed in-actor so the projection
    /// serializes with turn pushes (no read-then-write window across a new
    /// prompt). `None` when nothing changed, else changed count + disk ack.
    ///
    /// `target_pin` (XW-ENC-AFFINITY-1, apex-mf6): the target row's
    /// `x-litellm-tags` pin (`None` = untagged) — feeds the switch-time gate
    /// on the AZ->AZ row (the store keeps the ciphertext only when the item
    /// mint tag is compatible with the target pin).
    ///
    /// `route` (apex-waj.35, SPEC-W2 PA-5): the target row's route tuple, built by the
    /// shell from the row the switch lands on. The boundary below comes out of the ROUTE
    /// and the slug-derived construction that used to sit here is gone: `model_boundary_class`
    /// answers from a different vocabulary than the row's own `ApiBackend`, so keeping it
    /// would put the two axes of the same switch back into disagreement by default. Neither
    /// value is ever derived from `target_model` here — PA-5 forbids it and the
    /// `route_tuple_reaches_the_projector_from_the_actor` test kills a mutant that tries it.
    pub(super) fn project_switch_history(
        &mut self,
        target_model: &str,
        target_pin: Option<&str>,
        route: &xai_grok_sampling_types::conversation::projection::TargetRoute,
    ) -> Option<(usize, StripAck)> {
        debug_assert!(
            self.state.answer_window.is_empty() && self.state.deferred_pushes.is_empty(),
            "project_switch_history must run through replace_history_releasing_answer_window"
        );
        let boundary = route.boundary();
        // apex-waj.35 (ruling `map/RULINGS-o1o5.md` §"O3, run 5"): this pass deliberately does
        // NOT persist `route.admission()`. The row's `supports_search_tool` flag belongs to the
        // `SamplingConfig` the switch installs a few statements earlier, and
        // `build_conversation_request` reads it from there; a second writer here would be a
        // second, independent answer to "which row is this session on" — the thing the ruling
        // removed the separate publication command to eliminate. The route's admission half has
        // no production reader yet: `projection.rs::discovery_tier` (`projection.rs:980`,
        // `#[allow(dead_code)]` there) is its only consumer and all of its call sites are in
        // that file's test module (`projection.rs:1008` onward) — those projector arms are
        // apex-waj.2.
        let (changed, disk_ack) =
            self.rewrite_history(HistoryRewrite::SwitchProjection, |conversation| {
                let projected =
                    xai_grok_sampling_types::conversation::projection::project_switch_history(
                        conversation,
                        target_model,
                        boundary,
                        target_pin,
                        route,
                    )
                    .items;
                let changed = projection_changed_count(conversation, &projected);
                if changed > 0 {
                    *conversation = projected;
                    tracing::info!(
                        target_model,
                        changed,
                        "switch-time projection applied to stored conversation"
                    );
                }
                changed
            });
        disk_ack.map(|ack| (changed, ack))
    }

    /// Make memory match the disk-authoritative switch for one generation.
    pub(super) fn converge_working_directory_switch(
        &mut self,
        generation: u64,
        authoritative: ConversationItem,
    ) {
        let existing = self
            .state
            .conversation
            .iter_mut()
            .find(|item| item.working_directory_switch_generation() == Some(generation));
        if let Some(existing) = existing {
            let old_tokens = super::state::estimate_item_tokens(existing);
            let new_tokens = super::state::estimate_item_tokens(&authoritative);
            self.state.estimated_tokens_since_model = if new_tokens >= old_tokens {
                self.state
                    .estimated_tokens_since_model
                    .saturating_add(new_tokens - old_tokens)
            } else {
                self.state
                    .estimated_tokens_since_model
                    .saturating_sub(old_tokens - new_tokens)
            };
            *existing = authoritative;
        } else {
            self.state.estimated_tokens_since_model +=
                super::state::estimate_item_tokens(&authoritative);
            self.state.conversation.push(authoritative);
            self.state.native.append_seq = self.state.native.append_seq.wrapping_add(1);
        }
    }

    /// Push any conversation item (user, assistant, or tool result) and persist it.
    pub(super) fn push_message(&mut self, item: ConversationItem) {
        let count_in_delta = !matches!(item, ConversationItem::Assistant(_));
        if count_in_delta {
            let estimated_tokens = super::state::estimate_item_tokens(&item);
            self.state.estimated_tokens_since_model += estimated_tokens;
            tracing::debug!(
                item_kind = item_kind_str(&item),
                estimated_tokens_delta = estimated_tokens,
                estimated_total = self.state.total_tokens + self.state.estimated_tokens_since_model,
                model_reported_total = self.state.total_tokens,
                "ChatState: push_message updated estimated_tokens_since_model"
            );
        }
        self.persist_and_push_message(item);
    }

    /// Run only the dedicated C11 discovery repair pass for a scoped set of `call_ids`
    /// (used by `ReleaseAnswerWindow { call_ids }`, F1, so an aborted turn's late drop
    /// guard repairs ONLY the calls it opened and never touches another turn's live Call
    /// or pre-empts ordinary tool-call handoff answers on cancel).
    pub(super) fn repair_dangling_client_discovery_only_for(
        &mut self,
        call_ids: &std::collections::BTreeSet<String>,
    ) {
        self.rewrite_history(HistoryRewrite::IntegrityRepair, |conversation| {
            let repaired = xai_grok_sampling_types::repair_dangling_client_discovery_calls_for(
                conversation,
                call_ids,
            );
            if repaired > 0 {
                tracing::info!(
                    repaired_count = repaired,
                    "Repaired dangling client discovery calls on scoped answer window release"
                );
            }
            repaired
        });
    }

    /// Push a tool result, keeping the first result for a call.
    /// A result for a call that already has one (a late real result after a
    /// cancel or harness halt answered it) is neither persisted nor appended:
    /// the model already saw the first answer, and the cancel stamp and ledger
    /// stay with it. Not in [`Self::push_message`], which assistant pushes share.
    pub(super) fn push_tool_result(&mut self, item: ConversationItem) {
        if self.is_late_tool_result(&item) {
            return;
        }
        self.observe_answer_window_on_committed_item(&item);
        self.push_message(item);
    }

    fn discovery_call_has_output(&self, call_id: &str) -> bool {
        self.state.conversation.iter().any(|existing| {
            matches!(
                existing,
                ConversationItem::Discovery { item }
                    if item.kind()
                        == xai_grok_sampling_types::conversation::tool_search::ToolSearchKind::Output
                        && item.call_id() == Some(call_id)
            )
        })
    }

    fn discovery_call_exists(
        &self,
        call_id: &str,
        call_kind: xai_grok_sampling_types::conversation::tool_search::ToolSearchKind,
    ) -> bool {
        self.state.conversation.iter().any(|existing| {
            matches!(
                existing,
                ConversationItem::Discovery { item }
                    if item.kind() == call_kind && item.call_id() == Some(call_id)
            )
        })
    }

    /// Reject an orphaned client-executed Discovery Output whose matching Call is absent
    /// from `self.state.conversation` (e.g., an un-aborted turn's answer arm pushing an
    /// Output after a mid-turn `handle_rewind` removed the Call).
    fn is_orphan_client_discovery_output(&self, item: &ConversationItem) -> bool {
        use xai_grok_sampling_types::conversation::tool_search::ToolSearchKind;
        let ConversationItem::Discovery { item: discovery } = item else {
            return false;
        };
        if !discovery.is_client_output() {
            return false;
        }
        let call_kind = match discovery.kind() {
            ToolSearchKind::Output => ToolSearchKind::Call,
            ToolSearchKind::InteractionsOutput => ToolSearchKind::InteractionsCall,
            _ => return false,
        };
        let Some(call_id) = discovery.call_id() else {
            return false;
        };
        if self.discovery_call_exists(call_id, call_kind) {
            return false;
        }
        tracing::warn!(
            call_id = %call_id,
            "Dropped an orphaned client Discovery Output: no matching Call in conversation"
        );
        true
    }

    /// C10 backstop (mirroring `is_late_tool_result`): detects a second Discovery
    /// Output for a `call_id` that already has an Output in history.
    fn is_late_discovery_output(&self, item: &ConversationItem) -> bool {
        let ConversationItem::Discovery { item: discovery } = item else {
            return false;
        };
        if discovery.kind()
            != xai_grok_sampling_types::conversation::tool_search::ToolSearchKind::Output
        {
            return false;
        }
        let Some(call_id) = discovery.call_id() else {
            return false;
        };
        if !self.discovery_call_has_output(call_id) {
            return false;
        }
        tracing::error!(
            call_id = %call_id,
            "Dropped a duplicate Discovery Output: the call_id already has an Output (C10 backstop)"
        );
        true
    }

    /// C10 open/close bookkeeping on committed non-Assistant items:
    /// - Open: committed client-executed Discovery `Call` adds its `call_id` to
    ///   `state.answer_window` (unless already answered in history).
    /// - Close: Discovery `Output` removes its `call_id` from `state.answer_window`.
    fn observe_answer_window_on_committed_item(&mut self, item: &ConversationItem) {
        let ConversationItem::Discovery { item: discovery } = item else {
            return;
        };
        use xai_grok_sampling_types::conversation::tool_search::ToolSearchKind;
        match discovery.kind() {
            ToolSearchKind::Call if discovery.is_client_executed() => {
                if let Some(call_id) = discovery.call_id()
                    && !self.discovery_call_has_output(call_id)
                {
                    self.state.answer_window.insert(call_id.to_owned());
                }
            }
            ToolSearchKind::Output => {
                if let Some(call_id) = discovery.call_id() {
                    self.state.answer_window.remove(call_id);
                }
            }
            _ => {}
        }
    }

    /// The keep-first check shared by every append path that can carry a
    /// `ToolResult`: [`Self::push_tool_result`], model output and the
    /// user-message pushes (the Selected native peer flush submits its buffered
    /// results as a user-message batch). Logs and returns `true` when `item` is a
    /// result for a call that already has one. (b′) in the integrity pass is the
    /// backstop for anything installed wholesale (load, replace, compaction).
    fn is_late_tool_result(&self, item: &ConversationItem) -> bool {
        let ConversationItem::ToolResult(result) = item else {
            return false;
        };
        if !xai_grok_sampling_types::tool_call_has_result(
            &self.state.conversation,
            &result.tool_call_id,
        ) {
            return false;
        }
        tracing::info!(
            tool_call_id = %result.tool_call_id,
            "Dropped a late tool result: the call already has a result (keep-first)"
        );
        true
    }

    /// Persist model output already included in the provider's usage total.
    pub(super) fn push_model_output(&mut self, item: ConversationItem) {
        if self.is_late_tool_result(&item) {
            return;
        }
        self.observe_answer_window_on_committed_item(&item);
        self.persist_and_push_message(item);
    }

    /// Persist model output whose provider response omitted usage.
    pub(super) fn push_unreported_model_output(&mut self, item: ConversationItem) {
        if self.is_late_tool_result(&item) {
            return;
        }
        if self.is_late_discovery_output(&item) {
            debug_assert!(
                false,
                "C10 backstop hit: duplicate Discovery Output pushed for an already-answered call_id"
            );
            if let Some(call_id) = item.discovery().and_then(|d| d.call_id()) {
                self.state.answer_window.remove(call_id);
            }
            return;
        }
        if self.is_orphan_client_discovery_output(&item) {
            // Drop the orphan without appending, and remove its call_id from `answer_window`
            // so `ChatStateCommand::PushUnreportedModelOutput` flushes `deferred_pushes` if
            // this was the last open id.
            if let Some(call_id) = item.discovery().and_then(|d| d.call_id()) {
                self.state.answer_window.remove(call_id);
            }
            return;
        }
        self.observe_answer_window_on_committed_item(&item);
        self.state.estimated_tokens_since_model += super::state::estimate_item_tokens(&item);
        self.persist_and_push_message(item);
    }

    fn persist_and_push_message(&mut self, item: ConversationItem) {
        self.persistence.persist_message(&item);
        if let Some((disk_items, _)) = self.state.native.load_disk_baseline.as_mut() {
            disk_items.push(item.clone());
        }
        self.state.conversation.push(item);
        self.state.native.append_seq = self.state.native.append_seq.wrapping_add(1);
        self.note_native_history_change();
    }

    /// Push a user message, repairing dangling tool calls first so cancel/crash tails stay consistent.
    /// Also runs [`prune_retained_conversation`] to hard-clear very old tool results in memory.
    pub(super) fn push_user_message(&mut self, item: ConversationItem) {
        self.push_user_message_with_repair_reason(item, DanglingToolCallReason::UserCancelled);
    }

    /// Push a batch of user-lane items without running integrity repair between paired
    /// non-User items of the same batch (prevents mid-batch C11 from splitting a `[Call, Output]`
    /// pair delivered together), while still repairing if a `User` item arrives after a
    /// non-User item pushed earlier in the same batch (e.g. `[Call, User]`).
    pub(super) fn push_user_messages_batch(&mut self, items: Vec<ConversationItem>) {
        if items.is_empty() {
            return;
        }
        let mut repaired = false;
        let mut pushed_non_user_since_repair = false;
        let mut pushed_any = false;
        for item in items {
            if self.is_late_tool_result(&item) {
                continue;
            }
            let is_user_item = matches!(&item, ConversationItem::User(_));
            if !repaired || (is_user_item && pushed_non_user_since_repair) {
                use xai_grok_sampling_types::SyntheticReason as R;
                if matches!(
                    &item,
                    ConversationItem::User(u)
                        if u.synthetic_reason.starts_prompt_turn()
                            || matches!(
                                u.synthetic_reason,
                                R::AutoRecovery
                                    | R::StopHookFeedback
                                    | R::GoalSummary
                                    | R::WorkingDirectorySwitch
                                    | R::Interjection
                            )
                ) {
                    self.pop_stranded_continue_reminder();
                }
                self.ensure_conversation_integrity_with_reason(
                    DanglingToolCallReason::UserCancelled,
                );
                repaired = true;
                pushed_non_user_since_repair = false;
            }
            let estimated_tokens = super::state::estimate_item_tokens(&item);
            self.state.estimated_tokens_since_model += estimated_tokens;
            tracing::debug!(
                item_kind = item_kind_str(&item),
                estimated_tokens_delta = estimated_tokens,
                estimated_total = self.state.total_tokens + self.state.estimated_tokens_since_model,
                model_reported_total = self.state.total_tokens,
                "ChatState: push_user_messages_batch updated estimated_tokens_since_model"
            );
            self.persistence.persist_message(&item);
            if let Some((disk_items, _)) = self.state.native.load_disk_baseline.as_mut() {
                disk_items.push(item.clone());
            }
            self.state.conversation.push(item);
            self.state.native.append_seq = self.state.native.append_seq.wrapping_add(1);
            if !is_user_item {
                pushed_non_user_since_repair = true;
            }
            pushed_any = true;
        }
        if pushed_any {
            self.note_native_history_change();
            self.prune_retained_conversation();
        }
    }

    /// Like [`Self::push_user_message`] but takes an explicit repair reason.
    pub(super) fn push_user_message_with_repair_reason(
        &mut self,
        item: ConversationItem,
        reason: DanglingToolCallReason,
    ) {
        // Checked before integrity repair, so a result that answers a still-dangling
        // call is appended exactly as before; only a second result is dropped.
        if self.is_late_tool_result(&item) {
            return;
        }
        // A turn-starting or mid-turn user item landing on a trailing continue reminder
        // means the continuation is dead — the stranded reminder must not sit before the new instruction.
        // A live reminder is never trailing here: its continuation is still in flight.
        {
            use xai_grok_sampling_types::SyntheticReason as R;
            if matches!(
                &item,
                ConversationItem::User(u)
                    if u.synthetic_reason.starts_prompt_turn()
                        || matches!(
                            u.synthetic_reason,
                            R::AutoRecovery
                                | R::StopHookFeedback
                                | R::GoalSummary
                                | R::WorkingDirectorySwitch
                                | R::Interjection
                        )
            ) {
                self.pop_stranded_continue_reminder();
            }
        }
        self.ensure_conversation_integrity_with_reason(reason);
        let estimated_tokens = super::state::estimate_item_tokens(&item);
        self.state.estimated_tokens_since_model += estimated_tokens;
        tracing::debug!(
            item_kind = item_kind_str(&item),
            estimated_tokens_delta = estimated_tokens,
            estimated_total = self.state.total_tokens + self.state.estimated_tokens_since_model,
            model_reported_total = self.state.total_tokens,
            "ChatState: push_user_message updated estimated_tokens_since_model"
        );
        self.persistence.persist_message(&item);
        if let Some((disk_items, _)) = self.state.native.load_disk_baseline.as_mut() {
            disk_items.push(item.clone());
        }
        self.state.conversation.push(item);
        self.state.native.append_seq = self.state.native.append_seq.wrapping_add(1);
        self.note_native_history_change();
        self.prune_retained_conversation();
    }

    /// Eagerly hard-clear tool results from very old turns in the retained conversation.
    /// Unlike API-copy pruning, this mutates `self.state.conversation` after every user turn.
    /// `updates.jsonl` is never touched, so replay stays intact; synthetic User items raise the age threshold.
    pub(super) fn prune_retained_conversation(&mut self) -> usize {
        if !self.pruning_config.enabled {
            return 0;
        }
        // Fast exit: not enough turns have elapsed for any hard-clear to apply.
        if self.state.prompt_index < self.pruning_config.hard_clear_age_turns {
            return 0;
        }

        // Synthetic User items are not real turns (they do not increment `prompt_index`).
        // Raise the clearing threshold by their count so a result is never cleared before
        // `hard_clear_age_turns` real turns have elapsed.
        let total_user_items = self
            .state
            .conversation
            .iter()
            .filter(|i| matches!(i, ConversationItem::User(_)))
            .count();
        let synthetic_count = total_user_items.saturating_sub(self.state.prompt_index);
        let effective_threshold = self
            .pruning_config
            .hard_clear_age_turns
            .saturating_add(synthetic_count);

        let before_bytes = self.conversation_content_bytes();
        let (cleared, _) = self.rewrite_history(HistoryRewrite::RetainedPrune, |conversation| {
            let mut cleared = 0usize;
            let mut turn_from_end: usize = 0;
            let mut seen_first_user = false;

            for item in conversation.iter_mut().rev() {
                if matches!(item, ConversationItem::User(_)) {
                    if seen_first_user {
                        turn_from_end += 1;
                    }
                    seen_first_user = true;
                    continue;
                }

                let ConversationItem::ToolResult(tr) = item else {
                    continue;
                };

                if turn_from_end < effective_threshold {
                    continue;
                }

                if tr.content.as_ref() != HARD_CLEAR_PLACEHOLDER {
                    tr.content = std::sync::Arc::<str>::from(HARD_CLEAR_PLACEHOLDER);
                    cleared += 1;
                }
            }
            cleared
        });

        if cleared > 0 {
            let after_bytes = self.conversation_content_bytes();
            tracing::debug!(
                hard_cleared = cleared,
                bytes_freed = before_bytes.saturating_sub(after_bytes),
                conversation_len = self.state.conversation.len(),
                "ChatState: in-memory tool-result prune"
            );
        }

        cleared
    }

    /// Approximate byte footprint of all string content in the conversation.
    /// Used for before/after measurement logging when pruning runs.
    fn conversation_content_bytes(&self) -> usize {
        self.state
            .conversation
            .iter()
            .map(item_content_bytes)
            .sum()
    }
}

/// One item's byte footprint for `ChatStateActor::conversation_content_bytes`, split out
/// so the per-variant accounting — which is a decision, not arithmetic — is testable
/// without driving the actor (cut review R2L2-10).
fn item_content_bytes(item: &ConversationItem) -> usize {
    match item {
        ConversationItem::System(s) => s.content.len(),
        ConversationItem::User(u) => u
            .content
            .iter()
            .map(|p| match p {
                ContentPart::Text { text } => text.len(),
                ContentPart::Image { url } => url.len(),
            })
            .sum::<usize>(),
        ConversationItem::Assistant(a) => a.content.len(),
        ConversationItem::ToolResult(tr) => tr.content.len(),
        ConversationItem::BackendToolCall(b) => b.text_summary().len(),
        ConversationItem::Reasoning(r) => {
            xai_grok_sampling_types::reasoning_item_text(r).len()
                + r.encrypted_content.as_deref().map(str::len).unwrap_or(0)
        }
        // The whole payload, not the ~30-byte summary: this number is the
        // before/after signal for the retained-prune pass, and a
        // `tool_search_output` carries the loaded tool definitions — charging
        // it at its summary would report a multi-KB retained item as noise and
        // hide exactly the weight the prune is measured against.
        ConversationItem::Discovery { item } => item.estimated_model_visible_len(),
    }
}

impl ChatStateActor {
    /// Record accumulated token usage and emit an event.
    pub(super) fn record_token_usage(&mut self, total_tokens: u64) {
        self.state.estimated_tokens_since_model = 0;
        self.state.estimate_at_last_response =
            super::state::estimate_conversation_tokens(&self.state.conversation);
        self.state.total_tokens = total_tokens;
        self.send_event(ChatStateEvent::TokensUpdated { total_tokens });
    }

    /// Stash the per-turn `TokenUsage` from the most recent model response.
    /// No event is emitted — this slot is read on demand at `PromptResponse`
    /// construction time, not pushed to subscribers.
    pub(super) fn record_last_turn_usage(&mut self, usage: xai_grok_sampling_types::TokenUsage) {
        self.state.last_turn_usage = Some(usage);
    }

    pub(super) fn record_model_call_usage(
        &mut self,
        model_id: Option<String>,
        usage: &xai_grok_sampling_types::TokenUsage,
        api_duration_ms: Option<u64>,
        cost_usd_ticks: Option<i64>,
    ) {
        let model_key = match model_id.as_deref() {
            Some(id) if !id.is_empty() => id,
            _ => self.state.sampling_config.model.as_str(),
        }
        .to_owned();
        self.state
            .prompt_usage
            .get_or_insert_default()
            .record_main_loop_call(&model_key, usage, api_duration_ms, cost_usd_ticks);
        self.state.session_usage.record_main_loop_call(
            &model_key,
            usage,
            api_duration_ms,
            cost_usd_ticks,
        );
    }

    pub(super) fn record_subagent_usage(
        &mut self,
        by_model: &[(String, crate::usage::UsageTotals)],
        attribute_to_prompt: bool,
        incomplete: bool,
    ) {
        if by_model.is_empty() && !incomplete {
            return;
        }
        if attribute_to_prompt {
            self.state
                .prompt_usage
                .get_or_insert_default()
                .record_subagent(by_model, incomplete);
        }
        // The session ledger always folds, even when usage is not attributable to the open prompt.
        // Reporting that gap is the coordinator's sticky flag — never mark a different live prompt's ledger.
        self.state
            .session_usage
            .record_subagent(by_model, incomplete);
    }

    pub(super) fn mark_usage_incomplete(&mut self, prompt: bool, session: bool) {
        if prompt {
            self.state
                .prompt_usage
                .get_or_insert_default()
                .mark_incomplete();
        }
        if session {
            self.state.session_usage.mark_incomplete();
        }
    }

    pub(super) fn increment_prompt_index(&mut self) {
        self.state.prompt_usage = None;
        self.state.prompt_index += 1;
        self.send_event(ChatStateEvent::PromptIndexChanged {
            new_index: self.state.prompt_index,
        });
    }

    /// Reseed `total_tokens` after a conversation rewrite.
    /// Scales `base_estimate` by the provider-confirmed ratio, capped at the pre-rewrite total.
    pub(super) fn reseed_total_tokens(&self, base_estimate: u64) -> u64 {
        // kp-bud: the cap is the full estimate, model-reported total plus the delta since it
        // (formal HANDOFF-formal-kpbud-compaction-discovery.md section B). Capping at
        // `total_tokens` alone dropped a delta a reconcile or a push had added.
        let pre_replace_total = self.state.total_tokens;
        let pre_replace_estimate = self
            .state
            .total_tokens
            .saturating_add(self.state.estimated_tokens_since_model);
        let mut estimated_tokens =
            if pre_replace_total > 0 && self.state.estimate_at_last_response > 0 {
                let ratio = pre_replace_total as f64 / self.state.estimate_at_last_response as f64;
                (base_estimate as f64 * ratio).round() as u64
            } else {
                base_estimate
            };
        // Over-counting fires premature compaction; an under-count self-heals
        // on the next model response.
        if pre_replace_total > 0 {
            estimated_tokens = estimated_tokens.min(pre_replace_estimate);
        }
        estimated_tokens
    }

    /// Replace the entire conversation, persist, re-estimate `total_tokens`, and emit reset events.
    /// `is_compaction` only marks the turn capture; the reseed math is the same for every rewrite.
    pub(super) fn replace_conversation(
        &mut self,
        items: Vec<ConversationItem>,
        is_compaction: bool,
    ) {
        debug_assert!(
            self.state.answer_window.is_empty() && self.state.deferred_pushes.is_empty(),
            "whole-history replace_conversation must run through replace_history_releasing_answer_window"
        );
        self.replace_conversation_inner(items, is_compaction);
    }

    fn replace_conversation_inner(
        &mut self,
        items: Vec<ConversationItem>,
        is_compaction: bool,
    ) {
        if is_compaction
            && self.rewrites_settle()
            && let Ok(base_boundary) =
                crate::persistence::native::history_boundary(&self.state.conversation)
        {
            // n15 split: a compaction is a native compound, or the guarded replace on the plain
            // path; memory waits for its ack either way.
            self.state.native.pending_rewrite =
                Some(crate::persistence::native::NativeRewriteIntent {
                    kind: "compaction",
                    base_len: self.state.conversation.len(),
                    base_boundary,
                    image: items,
                    compaction: true,
                    reseed: true,
                    strip_backup: false,
                });
            return;
        }
        self.snapshot_turn_slice();
        if is_compaction && let Some(cap) = &mut self.state.turn_capture {
            cap.compaction_occurred = true;
        }
        // `harness_trace_buffer` / `harness_trace_turns` intentionally untouched:
        // the planner/verifier subagents ran, so their sealed trace turns survive
        // a conversation replace (same intent as the `TruncateToPromptIndex` arm).
        self.state.native.loaded_pin = None; // kp-wedge item 1: a whole-file write
        self.state.native.load_disk_baseline = None;
        self.state.native.unsettled_primary_commits.clear();
        self.persistence.replace_history(&items);
        let base_estimate = super::state::estimate_conversation_tokens(&items);
        let estimated_tokens = self.reseed_total_tokens(base_estimate);
        self.state.conversation = items;
        self.note_native_history_change();
        self.state.estimated_tokens_since_model = 0;
        self.state.total_tokens = estimated_tokens;
        self.state.estimate_at_last_response = base_estimate;
        self.rebase_turn_capture_offset();
        self.send_event(ChatStateEvent::ConversationReset {
            new_len: self.state.conversation.len(),
        });
        self.send_event(ChatStateEvent::TokensUpdated {
            total_tokens: estimated_tokens,
        });
    }

    /// Atomically swap the leading `System` message with `prompt` (or insert one).
    /// Runs in the actor loop so it serializes with turn pushes — no lost-update on mid-turn reconnect.
    /// Clone, do not `mem::take`: `replace_conversation` snapshots the turn-capture tail first.
    pub(super) fn replace_system_head(&mut self, prompt: &str) -> bool {
        if let Some(ConversationItem::System(sys)) = self.state.conversation.first()
            && crate::conversation_util::canonical_system_prompt_eq(sys.content.as_ref(), prompt)
        {
            return false;
        }
        let mut conversation = self.state.conversation.clone();
        let changed =
            crate::conversation_util::replace_or_insert_system_head(&mut conversation, prompt);
        debug_assert!(changed, "head mismatch must produce a change");
        self.replace_conversation_inner(conversation, false);
        changed
    }

    /// `replace_system_head` through the guarded settle (formal's N1: the model switch's
    /// system-prompt swap). Memory takes the new head on the ack.
    pub(super) fn replace_system_head_guarded(&mut self, prompt: &str) -> bool {
        if let Some(ConversationItem::System(sys)) = self.state.conversation.first()
            && crate::conversation_util::canonical_system_prompt_eq(sys.content.as_ref(), prompt)
        {
            return false;
        }
        let mut conversation = self.state.conversation.clone();
        let changed =
            crate::conversation_util::replace_or_insert_system_head(&mut conversation, prompt);
        debug_assert!(changed, "head mismatch must produce a change");
        self.replace_conversation_guarded_inner(conversation);
        changed
    }

    /// Restore all state fields from a snapshot.
    pub(super) fn restore_snapshot(&mut self, snap: ChatStateSnapshot) {
        debug_assert!(
            self.state.answer_window.is_empty() && self.state.deferred_pushes.is_empty(),
            "restore_snapshot must run through replace_history_releasing_answer_window"
        );
        self.snapshot_turn_slice();
        // Harness trace buffers are transient (not part of the snapshot) and
        // intentionally survive a restore — see `replace_conversation`.
        let conversation_changed = self.state.conversation.len() != snap.conversation.len()
            || crate::persistence::native::history_boundary(&self.state.conversation).ok()
                != crate::persistence::native::history_boundary(&snap.conversation).ok();
        self.state.conversation = snap.conversation;
        if conversation_changed {
            self.state.native.load_disk_baseline = None;
        }
        self.state.native.unsettled_primary_commits.clear();
        self.note_native_history_change();
        self.state.native.install_generation =
            self.state.native.install_generation.saturating_add(1);
        self.rebase_turn_capture_offset();
        self.state.sampling_config = snap.sampling_config;
        self.clear_pending_projection_if_messages_client();
        // The snapshot's config carries its row's `supports_search_tool` flag and
        // `build_conversation_request` reads the flag off the installed config, so replacing the
        // config IS the refresh — a rewind to a pre-switch snapshot cannot leave the old row's
        // flag behind (apex-waj.35, ruling `map/RULINGS-o1o5.md` §"O3, run 5").
        self.state.prompt_index = snap.prompt_index;
        self.state.total_tokens = snap.total_tokens;
        self.state.estimated_tokens_since_model = 0;
        self.state.estimate_at_last_response = if snap.estimate_at_last_response > 0 {
            snap.estimate_at_last_response
        } else {
            super::state::estimate_conversation_tokens(&self.state.conversation)
        };
        self.state.agent_edited_paths = snap.agent_edited_paths;
        self.state.prompt_texts = snap.prompt_texts;
        self.state.stream_start_ms = snap.stream_start_ms;
        self.state.turn_start_ms = snap.turn_start_ms;
        self.state.last_compaction_prompt_index = snap.last_compaction_prompt_index;
        self.state.credentials = snap.credentials;
        // Drop abandoned prompt billing; session ledger is lifetime.
        self.state.prompt_usage = None;
    }

    /// If turn capture is active, append the current turn's tail items into
    /// `pre_replacement_messages` before an in-place mutation shifts or drops them.
    pub(super) fn snapshot_turn_slice(&mut self) {
        if let Some(cap) = &mut self.state.turn_capture {
            cap.pre_replacement_messages
                .extend_from_slice(Self::turn_tail(
                    &self.state.conversation,
                    cap.turn_start_offset,
                ));
        }
    }

    /// Re-base an active turn capture's start offset to the current conversation
    /// length after an in-place mutation, keeping the tail slice valid.
    pub(super) fn rebase_turn_capture_offset(&mut self) {
        if let Some(cap) = &mut self.state.turn_capture {
            cap.turn_start_offset = self.state.conversation.len();
        }
    }

    /// Fail-safe `conversation[offset..]` for turn capture.
    /// An out-of-range offset yields an empty slice — a raw index here SIGABRT-crashed a live CLI.
    /// Loud in dev via `debug_assert!`, with a prod breadcrumb via `error!`.
    pub(super) fn turn_tail(
        conversation: &[ConversationItem],
        offset: usize,
    ) -> &[ConversationItem] {
        debug_assert!(
            offset <= conversation.len(),
            "turn_start_offset {offset} > len {}",
            conversation.len()
        );
        conversation.get(offset..).unwrap_or_else(|| {
            tracing::error!(
                offset,
                len = conversation.len(),
                "turn-capture offset past conversation end; trace tail dropped"
            );
            &[]
        })
    }
}

#[cfg(test)]
mod tests {
    use super::item_content_bytes;
    use xai_grok_sampling_types::ConversationItem;

    /// A realistic loaded-tool set: the payload a `tool_search_output` carries back
    /// after the provider answers a search.
    fn loaded_set_output() -> ConversationItem {
        use xai_grok_sampling_types::conversation::tool_search::ToolSearchItem;
        let tools: Vec<serde_json::Value> = (0..40)
            .map(|i| {
                serde_json::json!({
                    "type": "function",
                    "name": format!("crm_prune_fixture_tool_{i:02}"),
                    "parameters": { "type": "object", "properties": {
                        "customer_id": { "type": "string" } } }
                })
            })
            .collect();
        ConversationItem::Discovery {
            item: ToolSearchItem::from_wire(serde_json::json!({
                "type": "tool_search_output",
                "id": "tso_prune_fixture",
                "call_id": "call_prune_fixture",
                "status": "completed",
                "execution": "client",
                "tools": tools
            }))
            .expect("fixture is a tool_search item"),
        }
    }

    /// The retained-prune before/after signal must charge a discovery row at its whole
    /// payload. Charging it at the bounded summary reports a multi-KB retained item as
    /// noise and hides exactly the weight the prune is measured against (cut review
    /// R2L2-10: this arm was booked as "no behavioural claim" with no test).
    #[test]
    fn the_prune_charge_of_a_discovery_row_is_its_payload_not_its_summary() {
        let item = loaded_set_output();
        let payload = item
            .discovery()
            .expect("fixture is a discovery row")
            .estimated_model_visible_len();
        assert!(
            payload > 4_000,
            "fixture must be a realistically large loaded set, got {payload} bytes"
        );
        assert_eq!(item_content_bytes(&item), payload, "the payload is the charge");
        assert!(
            item_content_bytes(&item) > item.text_content().len(),
            "the summary must never be the charge: summary {} bytes vs charge {}",
            item.text_content().len(),
            payload
        );
    }
}

#[cfg(test)]
thread_local! {
    /// Tests that drive the skip branch on purpose silence its debug assert.
    pub(super) static PARTNER_SKIP_EXPECTED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// formal item 6: per-item history digests, the alignment key for carrying slice ends.
fn unsettled_item_digests(conversation: &[ConversationItem]) -> Vec<Option<String>> {
    conversation
        .iter()
        .map(|item| {
            crate::persistence::native::history_boundary(std::slice::from_ref(item))
                .ok()
                .map(|boundary| boundary.digest)
        })
        .collect()
}

/// formal item 6 (harness-lab 3d9031f, ASB_tracked_live__Bound): carry a slice end from the
/// history before a rewrite to the history after it. Always errs low: a slice end that lands too
/// early only misses a rollback (the entry is then dropped and logged), while one too late could
/// reach the live turn.
/// - Same length and unchanged: the end stays.
/// - Shorter and a subsequence: removal. Each kept item matches the latest possible earlier
///   item, so removed items count as early as possible; the end is the number of kept items
///   that were before it.
/// - Longer and a supersequence: insertion. Each old item matches the earliest possible new
///   item; the end follows the slice's last item.
/// - Anything else (an in-place edit, or one rewrite that both removes and inserts, formal F1,
///   harness-lab 5093801): keep the common prefix and suffix. An end inside the prefix stays,
///   an end past the start of the common suffix shifts by the length change, and an end whose
///   last item sits in the changed middle drops to the prefix length.
fn retarget_history_end(end: u64, before: &[Option<String>], after: &[Option<String>]) -> u64 {
    let end = usize::try_from(end).unwrap_or(usize::MAX).min(before.len());
    let fallback = || {
        let prefix = before
            .iter()
            .zip(after)
            .take_while(|(old, new)| old == new)
            .count();
        let suffix = before
            .iter()
            .rev()
            .zip(after.iter().rev())
            .take(before.len().min(after.len()) - prefix)
            .take_while(|(old, new)| old == new)
            .count();
        if end <= prefix {
            end
        } else if end > before.len() - suffix {
            end + after.len() - before.len()
        } else {
            prefix
        }
    };
    let new_end = if before == after {
        end
    } else if after.len() == before.len() {
        fallback()
    } else if after.len() < before.len() {
        let mut kept_before_end = 0usize;
        let mut next = before.len();
        let mut subsequence = true;
        for digest in after.iter().rev() {
            match before[..next].iter().rposition(|old| old == digest) {
                Some(position) => {
                    if position < end {
                        kept_before_end += 1;
                    }
                    next = position;
                }
                None => {
                    subsequence = false;
                    break;
                }
            }
        }
        if subsequence {
            kept_before_end
        } else {
            fallback()
        }
    } else {
        let mut next = 0usize;
        let mut last = None;
        let mut subsequence = true;
        for (index, digest) in before.iter().enumerate() {
            match after[next..].iter().position(|new| new == digest) {
                Some(offset) => {
                    if index + 1 == end {
                        last = Some(next + offset + 1);
                    }
                    next += offset + 1;
                }
                None => {
                    subsequence = false;
                    break;
                }
            }
        }
        match (subsequence, end) {
            (true, 0) => 0,
            (true, _) => last.unwrap_or_else(fallback),
            (false, _) => fallback(),
        }
    };
    u64::try_from(new_end).unwrap_or(u64::MAX)
}

/// formal apex nit B (harness-lab 6da28da): carry a committed floor (a count of committed
/// items) through a rewrite. Errs HIGH: a floor that lands late only misses a rollback; one that
/// lands early can roll back committed items.
fn retarget_committed_floor(floor: u64, before: &[Option<String>], after: &[Option<String>]) -> u64 {
    let floor = usize::try_from(floor).unwrap_or(usize::MAX).min(before.len());
    if before == after {
        return u64::try_from(floor).unwrap_or(u64::MAX);
    }
    let prefix = before
        .iter()
        .zip(after)
        .take_while(|(old, new)| old == new)
        .count();
    let suffix = before
        .iter()
        .rev()
        .zip(after.iter().rev())
        .take(before.len().min(after.len()) - prefix)
        .take_while(|(old, new)| old == new)
        .count();
    let new_floor = if floor <= prefix {
        floor
    } else if floor >= before.len() - suffix {
        floor + after.len() - before.len()
    } else {
        after.len() - suffix // a floor inside the changed middle moves to the common suffix's start
    };
    u64::try_from(new_floor).unwrap_or(u64::MAX)
}

/// formal F3 (harness-lab 5093801): carry a slice's first index (the reconcile's preferred
/// window) through a rewrite: the new end of the one-item slice that starts there, minus one.
/// Same err-low rule as retarget_history_end; a start that lands early only misses the
/// preferred window, and the reconcile's digest search still finds the slice.
fn retarget_history_start(start: u64, before: &[Option<String>], after: &[Option<String>]) -> u64 {
    let index = usize::try_from(start).unwrap_or(usize::MAX);
    if index >= before.len() {
        return retarget_history_end(start, before, after);
    }
    retarget_history_end(start.saturating_add(1), before, after).saturating_sub(1)
}

/// formal item 5 (harness-lab 3d9031f): the checkpoint's committed item count, trusted only
/// while memory's prefix still hashes to the checkpoint's history boundary (the same check as
/// reconcile_projection in actor/mod.rs). A plain rewrite on non-settling storage can change
/// history below it without a new checkpoint. The boundary is then unknown and this returns
/// usize::MAX: every index counts as possibly committed, so the rollback only takes slices that
/// hold an unlinked Discovery and never removes a server partner. That is the safe side: a missed
/// rollback, never a removed committed item.
fn trusted_committed_boundary(
    conversation: &[ConversationItem],
    boundary: &xai_grok_sampling_types::conversation::native_search_history::NativeHistoryBoundary,
    site: &'static str,
) -> usize {
    let intact = usize::try_from(boundary.items).ok().and_then(|items| {
        conversation.get(..items).filter(|prefix| {
            crate::persistence::native::history_boundary(prefix)
                .is_ok_and(|current| current == *boundary)
        })
    });
    match intact {
        Some(prefix) => prefix.len(),
        None => {
            tracing::debug!(
                site,
                items = boundary.items,
                "checkpoint history boundary no longer describes memory; committed boundary unknown"
            );
            usize::MAX
        }
    }
}

/// formal item 6: an unsettled primary entry matched no slice and leaves the unsettled set.
/// Counted in UNMATCHED_UNSETTLED_DROPS.
fn note_unmatched_unsettled_drop(
    site: &'static str,
    entry: &crate::persistence::native::UnsettledPrimaryCommit,
) {
    UNMATCHED_UNSETTLED_DROPS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    tracing::warn!(
        site,
        request = %entry.request,
        lease = entry.lease,
        attempt = entry.attempt,
        "unsettled primary entry matched no slice and is dropped"
    );
}

/// Process-wide count of unsettled primary entries dropped because they matched no slice.
pub(crate) static UNMATCHED_UNSETTLED_DROPS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// A partner skip drops the entry (DropEntry). It asserts in debug builds and logs in release. A
/// split pair cannot arise within one response (pause_turn is terminal), but a request that closes
/// a live-pending server call committed by the previous request reaches it.
fn note_partner_skip(site: &str, request: &str) {
    #[cfg(test)]
    let expected = PARTNER_SKIP_EXPECTED.with(std::cell::Cell::get);
    #[cfg(not(test))]
    let expected = false;
    debug_assert!(
        expected,
        "rollback skipped an entry: a Discovery partner is protected or committed ({site})"
    );
    tracing::warn!(
        site,
        request,
        "Rollback skipped an entry: a Discovery partner is protected or committed"
    );
}

/// Pair-complete rollback by call_id (formal RMOUT, apex r3 "remove-both"), group rule (formal
/// np-ship af572640e addendum 1): for every keyed Discovery half inside slice, the indices outside
/// slice that must leave with it. A Call takes its whole answer group: every Output with its
/// call_id after it, up to the next Call that reuses the id. An Output takes its governing Call
/// (the nearest earlier Call with its call_id) only when no other Output of that Call stays outside
/// slice. Reused call_ids in other responses are therefore never taken, and a duplicate Output
/// never orphans. A protected (view-linked or ledgered) or committed (below committed_boundary)
/// partner is never removed: Err when it is an Output of a Call in slice, since removing the Call
/// alone would orphan it; no partner when it is the Call of a server Output in slice, since the
/// Output leaves alone and the Call stays live-pending (fleet 5429d4779). Any other committed
/// partner is an Err, and so is a Discovery item in slice without a call_id.
fn discovery_partners_outside(
    conversation: &[ConversationItem],
    slice: std::ops::Range<usize>,
    protected: &std::collections::BTreeSet<usize>,
    committed_boundary: usize,
) -> Result<Vec<usize>, ()> {
    use xai_grok_sampling_types::conversation::tool_search::ToolSearchKind as K;
    let half = |idx: usize| -> Option<(bool, &str)> {
        let ConversationItem::Discovery { item } = conversation.get(idx)? else {
            return None;
        };
        let is_call = match item.kind() {
            K::Call | K::ServerToolUse | K::InteractionsCall => true,
            K::Output | K::ToolSearchToolResult | K::InteractionsOutput => false,
        };
        Some((is_call, item.call_id()?))
    };
    let is_server_output = |idx: usize| -> bool {
        let Some(ConversationItem::Discovery { item }) = conversation.get(idx) else {
            return false;
        };
        match item.kind() {
            K::ToolSearchToolResult => true,
            K::Output => item.is_server_executed(),
            _ => false,
        }
    };
    let mut partners = Vec::new();
    for idx in slice.clone() {
        let Some((is_call, call_id)) = half(idx) else {
            if matches!(conversation.get(idx), Some(ConversationItem::Discovery { .. })) {
                // An unkeyed Discovery half has no findable partner; removing it blind could
                // orphan the other half (formal np-ship item 7), so the entry is refused.
                return Err(());
            }
            continue;
        };
        let same = |other: usize, want_call: bool| {
            matches!(half(other), Some((c, id)) if c == want_call && id == call_id)
        };
        // The end (exclusive) of the answer group of the Call at call: the next Call reusing the id.
        let group_end = |call: usize| {
            (call + 1..conversation.len())
                .find(|&other| same(other, true))
                .unwrap_or(conversation.len())
        };
        if is_call {
            for other in idx + 1..group_end(idx) {
                if !same(other, false) || slice.contains(&other) {
                    continue;
                }
                if protected.contains(&other) || other < committed_boundary {
                    // Removing the Call alone would orphan its committed Output.
                    return Err(());
                }
                partners.push(other);
            }
            continue;
        }
        let Some(call) = (0..idx).rev().find(|&other| same(other, true)) else {
            continue;
        };
        if slice.contains(&call)
            || (call + 1..group_end(call))
                .any(|other| other != idx && same(other, false) && !slice.contains(&other))
        {
            // The Call leaves with the slice, or another of its Outputs stays and keeps it.
            continue;
        }
        if protected.contains(&call) || call < committed_boundary {
            if !is_server_output(idx) {
                return Err(());
            }
            // The server Output closes a committed live-pending server call (its request lost
            // its commit). The Output leaves alone; the committed Call stays live-pending, which
            // the Selected projection keeps by design (fleet 5429d4779).
            continue;
        }
        partners.push(call);
    }
    partners.sort_unstable();
    partners.dedup();
    Ok(partners)
}

#[cfg(test)]
pub(super) fn discovery_partners_outside_for_test(
    conversation: &[ConversationItem],
    slice: std::ops::Range<usize>,
    protected: &std::collections::BTreeSet<usize>,
    committed_boundary: usize,
) -> Result<Vec<usize>, ()> {
    discovery_partners_outside(conversation, slice, protected, committed_boundary)
}

#[cfg(test)]
mod retarget_tests {
    use super::retarget_history_end;

    fn keys(items: &[&str]) -> Vec<Option<String>> {
        items.iter().map(|item| Some((*item).to_owned())).collect()
    }

    /// formal F1 (harness-lab 5093801, H_mixed__EndSafe V): one rewrite that removes an item
    /// before the slice end and inserts one after it (IntegrityRepair's dedup plus dangling
    /// repair in one closure) must not carry the end past the slice.
    #[test]
    fn retarget_mixed_remove_before_insert_after_never_overshoots() {
        // Slice "s" ends at 3; "a" is removed below it and "n" inserted just after it.
        let before = keys(&["a", "b", "s", "live"]);
        let after = keys(&["b", "s", "n", "live"]);
        let end = retarget_history_end(3, &before, &after);
        assert!(end <= 2, "the end stays at or before the slice's last item (index 1): {end}");
        // Net-shorter mixed edit (the fallback branch).
        let before = keys(&["a", "c", "b", "s", "live"]);
        let after = keys(&["b", "s", "n", "live"]);
        let end = retarget_history_end(4, &before, &after);
        assert!(end <= 2, "fallback: the end stays at or before the slice: {end}");
    }

    /// F1 keeps in-place edits exact away from the end: an edit below the slice (an image strip of
    /// an older item) or past it leaves the end where it was.
    #[test]
    fn retarget_in_place_edit_keeps_the_end() {
        let before = keys(&["img", "b", "s", "live"]);
        assert_eq!(retarget_history_end(3, &before, &keys(&["stripped", "b", "s", "live"])), 3);
        assert_eq!(retarget_history_end(3, &before, &keys(&["img", "b", "s", "edited"])), 3);
        assert_eq!(retarget_history_end(3, &before, &before), 3);
    }
}
